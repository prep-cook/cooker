//! Video and deferred chat jobs.

use super::*;
use crate::xai_media::JobKind;

/// The video job table: a job's charge is claimed once whatever order its admitted
/// polls settle in; a job id is found only by the caller that created it; a record expires three
/// hours after its last create or poll, though an admitted poll keeps it; and the table holds at
/// most its capacity of jobs and pending creates, refusing the next create until one frees. Image
/// and video jobs share the table and its capacity, and a poll of one kind never finds the other.
#[test]
fn video_job_table_scopes_bounds_and_charges_once() {
    for (name, capacity, steps) in charge_rows().into_iter().chain(lookup_rows()).chain(capacity_rows()) {
        run_row(name, capacity, steps);
    }
}

/// One operation on the job table and what it must answer.
enum Step {
    Clock(u64),
    /// A create by caller `who` answered with the job.
    Create(usize, &'static str),
    /// (slot, caller, job, admitted)
    Admit(usize, usize, &'static str, bool),
    /// (slot, charged)
    Settle(usize, bool),
    /// Poll `a` fails to publish its charge while poll `b` settles the same job: (a, b).
    FailWhileSettling(usize, usize),
    Release(usize),
    /// A create reserves its place before sending: (pending, caller, reserved).
    Reserve(usize, usize, bool),
    /// The pending create's response names the job.
    Named(usize, &'static str),
    /// The pending create failed.
    Failed(usize),
    /// A create of an image job by caller `who` answered with the job.
    CreateImage(usize, &'static str),
    /// (slot, caller, kind, job, admitted)
    AdmitAs(usize, usize, JobKind, &'static str, bool),
    /// An image create reserves its place: (pending, caller, reserved).
    ReserveImage(usize, usize, bool),
}

/// (what the row shows, table capacity, steps)
type Row = (&'static str, usize, Vec<Step>);

/// A job is charged once.
fn charge_rows() -> Vec<Row> {
    use Step::*;
    const H: u64 = 3 * 3600;
    vec![
        (
            "two polls admitted uncharged; one charges, a poll past expiry is refused, the other settles",
            2,
            vec![
                Create(0, "a"),
                Admit(0, 0, "a", true),
                Admit(1, 0, "a", true),
                Clock(1),
                Settle(0, true),
                Release(0),
                Clock(H + 2),
                Admit(2, 0, "a", false),
                Settle(1, false),
                Release(1),
                Admit(2, 0, "a", false),
            ],
        ),
        (
            "a job admitted before expiry: no new poll after it, its first settlement charges",
            2,
            vec![
                Create(0, "b"),
                Admit(0, 0, "b", true),
                Clock(H + 1),
                Admit(1, 0, "b", false),
                Settle(0, true),
                Release(0),
                Admit(1, 0, "b", false),
            ],
        ),
        (
            "a charge whose publication fails while another poll settles is that poll's",
            2,
            vec![
                Create(0, "z"),
                Admit(0, 0, "z", true),
                Admit(1, 0, "z", true),
                FailWhileSettling(0, 1),
                Settle(0, false),
            ],
        ),
        (
            "two first settlements: one charges",
            2,
            vec![
                Create(0, "c"),
                Admit(0, 0, "c", true),
                Admit(1, 0, "c", true),
                Settle(1, true),
                Settle(0, false),
            ],
        ),
    ]
}

/// Who finds a job, and until when.
fn lookup_rows() -> Vec<Row> {
    use Step::*;
    const H: u64 = 3 * 3600;
    vec![
        ("a job never created", 2, vec![Admit(0, 0, "d", false)]),
        (
            "another caller's job is not found, and its own caller's still is",
            2,
            vec![Create(0, "e"), Admit(0, 1, "e", false), Admit(1, 0, "e", true)],
        ),
        (
            "a poll restarts expiry: three hours after creation a polled job is live, three after its poll it is gone",
            2,
            vec![
                Create(0, "f"),
                Clock(H - 1),
                Admit(0, 0, "f", true),
                Release(0),
                Clock(H + 1),
                Admit(0, 0, "f", true),
                Release(0),
                Clock(2 * H + 1),
                Admit(0, 0, "f", false),
            ],
        ),
    ]
}

/// The bounded table and the two job kinds in it.
fn capacity_rows() -> Vec<Row> {
    use Step::*;
    const H: u64 = 3 * 3600;
    vec![
        (
            "a full table refuses a create; a failed create frees its place",
            2,
            vec![
                Reserve(0, 0, true),
                Reserve(1, 1, true),
                Reserve(2, 0, false),
                Failed(0),
                Reserve(2, 0, true),
                Named(1, "g"),
                Reserve(0, 1, false),
            ],
        ),
        (
            "an expired job frees its place for the next create; an admitted one does not",
            2,
            vec![
                Create(0, "h"),
                Create(1, "i"),
                Admit(0, 0, "h", true),
                Clock(H),
                Reserve(0, 0, true),
                Reserve(1, 1, false),
            ],
        ),
        (
            "an image job is not found on a video poll, nor a video job on an image poll",
            2,
            vec![
                CreateImage(0, "j"),
                AdmitAs(0, 0, JobKind::Video, "j", false),
                AdmitAs(0, 0, JobKind::Image, "j", true),
                Create(0, "k"),
                AdmitAs(1, 0, JobKind::Image, "k", false),
                AdmitAs(1, 0, JobKind::Video, "k", true),
            ],
        ),
        (
            "image and video jobs share one capacity",
            2,
            vec![
                CreateImage(0, "l"),
                Reserve(0, 1, true),
                ReserveImage(1, 0, false),
                Reserve(2, 1, false),
                Failed(0),
                ReserveImage(1, 0, true),
            ],
        ),
    ]
}

/// Runs one row's steps on a fresh table.
fn run_row(name: &str, capacity: usize, steps: Vec<Step>) {
    use crate::xai_media::{JobBinding, Slot, VideoJobs};
    use Step::*;
    let callers: [crate::exec::Caller; 2] = std::array::from_fn(|i| crate::exec::Caller {
        principal: format!("client-key-{i}"),
        source: "authorization",
        provider: "config-inline".into(),
    });
    let time: Arc<Mutex<Duration>> = Arc::default();
    let base = std::time::Instant::now();
    let now = time.clone();
    let jobs = VideoJobs::with_clock(Arc::new(move || base + *now.lock().unwrap()), capacity);
    let mut held: [Option<crate::xai_media::Admission>; 3] = [None, None, None];
    let mut pending: [Option<Slot>; 3] = [None, None, None];
    let binding = || JobBinding {
        credential: "xai-1".into(),
        model: "grok-imagine-video".into(),
    };
    for (i, step) in steps.into_iter().enumerate() {
        match step {
            Clock(seconds) => *time.lock().unwrap() = Duration::from_secs(seconds),
            Create(who, job) => drop(
                jobs.reserve(&callers[who], JobKind::Video, binding())
                    .unwrap()
                    .created(job),
            ),
            CreateImage(who, job) => drop(
                jobs.reserve(&callers[who], JobKind::Image, binding())
                    .unwrap()
                    .created(job),
            ),
            Admit(slot, who, job, admitted) => {
                held[slot] = jobs.admit(&callers[who], JobKind::Video, job);
                assert_eq!(held[slot].is_some(), admitted, "{name}: step {i}");
                assert_eq!(
                    jobs.binding(&callers[who], JobKind::Video, job).is_some(),
                    admitted,
                    "{name}: step {i}, binding"
                );
            }
            AdmitAs(slot, who, kind, job, admitted) => {
                held[slot] = jobs.admit(&callers[who], kind, job);
                assert_eq!(held[slot].is_some(), admitted, "{name}: step {i}");
                assert_eq!(
                    jobs.binding(&callers[who], kind, job).is_some(),
                    admitted,
                    "{name}: step {i}, binding"
                );
            }
            Settle(slot, charged) => {
                let admission = held[slot].as_ref().expect("an admitted poll");
                assert_eq!(admission.settle(), charged, "{name}: step {i}");
            }
            FailWhileSettling(a, b) => fail_while_settling(&mut held, a, b, &format!("{name}: step {i}")),
            Release(slot) => held[slot] = None,
            Reserve(slot, who, reserved) => {
                pending[slot] = jobs.reserve(&callers[who], JobKind::Video, binding());
                assert_eq!(pending[slot].is_some(), reserved, "{name}: step {i}");
            }
            ReserveImage(slot, who, reserved) => {
                pending[slot] = jobs.reserve(&callers[who], JobKind::Image, binding());
                assert_eq!(pending[slot].is_some(), reserved, "{name}: step {i}");
            }
            Named(slot, job) => drop(pending[slot].take().unwrap().created(job)),
            Failed(slot) => pending[slot] = None,
        }
    }
}

/// Poll `a` fails to publish its charge while poll `b` settles the same job.
fn fail_while_settling(held: &mut [Option<crate::xai_media::Admission>; 3], a: usize, b: usize, at: &str) {
    let other = held[b].take().expect("an admitted poll");
    let mut racer = None;
    let failed = held[a].as_ref().expect("an admitted poll").settle_with(|| {
        let settling = std::thread::spawn(move || other.settle());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!settling.is_finished(), "{at}, the other poll waits");
        racer = Some(settling);
        Err(())
    });
    assert_eq!(failed, Err(()), "{at}");
    let charged = racer.unwrap().join().unwrap();
    assert!(charged, "{at}, the waiting poll charges the job");
}

/// A deferred xAI Chat job (X11): its create returns xAI's request id, only the creator's
/// polls are admitted and only as a Chat job, pending is an empty 202, a completion is the
/// Chat response charged once however often it is polled, a failed job is an error, and an
/// expired job is not found. Nothing is retried after a send.
#[tokio::test]
async fn deferred_chat_jobs_bind_to_their_caller_kind_and_charge_once() {
    let cfg = Config::default();
    let scenario = serde_json::json!({
        "config_auth": -1, "metadata": {},
        "attributes": {"api_key":"fake-upstream", "using_api":"true"},
        "op":"execute", "source":"openai", "model":"grok-4(low)", "caller_key":"owner",
        "payload":r#"{"model":"grok-4(low)","messages":[{"role":"user","content":"hi"}],"deferred":true}"#
    });
    let target: Arc<Mutex<String>> = Arc::default();
    let sent = target.clone();
    let mut executor = XaiExecutor::default().with_url_rewrite(move |url| redirect(url, &sent.lock().unwrap()));
    let clock: Arc<Mutex<Duration>> = Arc::default();
    let time = clock.clone();
    let base = std::time::Instant::now();
    executor.jobs = crate::xai_media::VideoJobs::with_clock(
        Arc::new(move || base + *time.lock().unwrap()),
        crate::xai_media::JOB_CAPACITY,
    );
    let complete = r#"{"id":"done","object":"chat.completion","created":1,"model":"grok-4","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
    let mut job = String::new();
    // (case, upstream status/body, expected status, upstream requests)
    let rows = [
        ("create", (200, r#"{"request_id":"job/1"}"#), Ok(200), true),
        ("pending", (202, ""), Ok(202), true),
        ("completed", (200, complete), Ok(200), true),
        ("repeated", (200, complete), Ok(200), true),
        ("failed poll", (500, r#"{"error":{"message":"boom"}}"#), Err(500), true),
        (
            "failed job",
            (200, r#"{"error":{"message":"job failed"}}"#),
            Err(502),
            true,
        ),
        ("other caller", (200, ""), Err(404), false),
        ("video id", (200, ""), Err(404), false),
        ("missing id", (200, r#"{"choices":[]}"#), Err(502), true),
        ("expired", (200, ""), Err(404), false),
        ("oauth", (200, ""), Err(400), false),
        ("stream", (200, ""), Err(400), false),
    ];
    for (case, (status, reply), expected, sends) in rows {
        let mock = Mock::start(&serde_json::json!({"status": status, "body": reply})).await;
        *target.lock().unwrap() = mock.addr.clone();
        let (recorder, _capture, sink) = crate::openai_compat_usage::sinks();
        let mut req = request(&scenario, sink);
        let mut c = credential(&scenario, &cfg);
        let poll = !matches!(case, "create" | "missing id" | "oauth" | "stream");
        if poll {
            req.alt = Some(crate::DEFERRED_CHAT_POLL.into());
            req.body = Bytes::from(serde_json::json!({"request_id": &job}).to_string());
        }
        match case {
            "pending" => *clock.lock().unwrap() = Duration::from_secs(10),
            "completed" => *clock.lock().unwrap() = Duration::from_secs(20),
            "repeated" => *clock.lock().unwrap() = Duration::from_secs(30),
            "failed poll" | "failed job" => *clock.lock().unwrap() = Duration::from_secs(40),
            "other caller" => req.caller.principal = "other".into(),
            "video id" => {
                drop(executor.jobs.created(&req.caller, "video"));
                req.body = Bytes::from_static(br#"{"request_id":"video"}"#);
            }
            "expired" => *clock.lock().unwrap() = Duration::from_secs(40 + 3 * 3600 + 1),
            "oauth" => {
                c.attributes.insert("using_api".into(), "false".into());
            }
            "stream" => req.body = Bytes::from_static(br#"{"model":"grok-4","stream":true,"deferred":true}"#),
            _ => {}
        }
        let result = executor.deferred_chat(&c, req, &cfg).await;
        match result {
            Ok(response) => {
                assert_eq!(response.status, expected.unwrap(), "{case}");
                let ResponseBody::Buffered(bytes) = response.body else {
                    panic!("{case}: deferred Chat is buffered")
                };
                if case == "create" {
                    let value: Value = serde_json::from_slice(&bytes).unwrap();
                    job = value["request_id"].as_str().expect("the job id").to_owned();
                    assert_eq!(job, "job/1", "{case}");
                } else if case == "pending" {
                    assert!(bytes.is_empty(), "{case}: an empty 202, not keepalive bytes");
                } else if matches!(case, "completed" | "repeated") {
                    let value: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(value["choices"][0]["message"]["content"], "ok", "{case}");
                }
            }
            Err(error) => assert_eq!(
                (error.status, error.scope),
                (expected.unwrap_err(), FailureScope::Request),
                "{case}: {error}"
            ),
        }
        let raw = mock.request();
        assert_eq!(raw.is_some(), sends, "{case}: one request or none");
        if let Some(raw) = raw {
            let path = if matches!(case, "create" | "missing id") {
                "POST /v1/chat/completions "
            } else {
                "GET /v1/chat/deferred-completion/job%2F1 "
            };
            assert!(raw.starts_with(path), "{case}: {raw}");
            if matches!(case, "create" | "missing id") {
                let sent: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(sent["deferred"], true, "{case}");
                assert_eq!(sent["model"], "grok-4", "{case}");
            }
        }
        let reports = recorder.0.lock().unwrap();
        let charges = reports
            .iter()
            .filter(|report| {
                matches!(report, crate::openai_compat_usage::Report::Body(_, data) if gj::get(data, "usage").exists())
            })
            .count();
        assert_eq!(
            charges,
            usize::from(case == "completed"),
            "{case}: the completion is charged once"
        );
    }
}
