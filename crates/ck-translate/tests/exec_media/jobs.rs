use super::*;

/// The stream a video request's records go to.
#[derive(Clone, Copy, Debug)]
enum Route {
    /// The execution contract: canonical records through the video codec.
    Contract,
    /// The execution contract onto a stream whose event limit cannot hold the usage record, so
    /// the attempt fails without publishing it.
    ContractNoRoom,
}

/// One video request through `route`: a create answered with `job` when `body` is `None`, else a
/// poll of `job` answered with `body`. Whether its usage was the job's charge.
async fn video_step(
    xai: &XaiExecutor,
    upstream: &StreamUpstream,
    route: Route,
    job: &'static str,
    body: Option<&str>,
) -> bool {
    let streams = match route {
        Route::ContractNoRoom => Streams::with_event_bytes(400),
        _ => Streams::new(),
    };
    let exchange = exchange(Provider::Xai, upstream, "grok-imagine-video");
    let ask = match body {
        None => ask(Media::VideoCreate, VIDEO),
        Some(_) => foreign(Media::VideoRetrieve, job),
    };
    let mut held = decoded(&streams, ask);
    let operation = Operation::Media(ask.op);
    let (outcome, records, ..) = run_on(xai, &streams, &exchange, &mut held, operation, false)
        .await
        .unwrap();
    match route {
        Route::ContractNoRoom => assert!(outcome.is_err(), "{job}: the usage record did not fit"),
        _ => outcome.unwrap_or_else(|e| panic!("{route:?} {job}: {e:?}")),
    }
    usages(&records)
        .iter()
        .any(|record| record["scope"] == format!("job:{job}"))
}

/// A video job's usage is charged once, at the first answer that reports it: every poll
/// settles against the executor's one job table.
#[tokio::test]
async fn video_job_usage_is_charged_once_at_its_first_report() {
    use Route::{Contract, ContractNoRoom};
    let done = r#"{"status":"done","usage":{"cost_in_usd_ticks":7}}"#;
    let pending = r#"{"status":"pending","usage":{"cost_in_usd_ticks":7}}"#;
    let large = r#"{"status":"done","usage":{"cost_in_usd_ticks":7,"input_tokens":1000000000000000000,"output_tokens":1000000000000000000,"total_tokens":2000000000000000000}}"#;
    // (label, steps as (route, job, poll answer; `None` for the job's create), charged per step)
    type Case = (
        &'static str,
        Vec<(Route, &'static str, Option<&'static str>)>,
        Vec<bool>,
    );
    let cases: Vec<Case> = vec![
        (
            "ten polls charge once",
            std::iter::once((Contract, "vid_1", None))
                .chain(std::iter::repeat_n((Contract, "vid_1", Some(done)), 10))
                .collect(),
            std::iter::once(false)
                .chain(std::iter::once(true))
                .chain(std::iter::repeat_n(false, 9))
                .collect(),
        ),
        (
            "a pending report is the charge and the finished one is not",
            vec![
                (Contract, "vid_4", None),
                (Contract, "vid_4", Some(pending)),
                (Contract, "vid_4", Some(done)),
            ],
            vec![false, true, false],
        ),
        (
            "a report whose publication failed leaves the charge to the next poll",
            vec![
                (Contract, "vid_5", None),
                (ContractNoRoom, "vid_5", Some(large)),
                (Contract, "vid_5", Some(large)),
                (Contract, "vid_5", Some(large)),
            ],
            vec![false, false, true, false],
        ),
    ];
    for (label, steps, expected) in cases {
        let replies = steps.iter().map(|(_, job, body)| match body {
            None => Reply::json(json!({"request_id": job}).to_string()),
            Some(body) => Reply::json(*body),
        });
        let upstream = StreamUpstream::start(replies.collect::<Vec<_>>()).await;
        let xai = XaiExecutor::with_client(wreq::Client::new());
        let mut charged = Vec::new();
        for (route, job, body) in steps {
            charged.push(video_step(&xai, &upstream, route, job, body).await);
        }
        assert_eq!(charged, expected, "{label}");
    }
}

/// A finished video's content: the file is fetched without the credential, the poll's usage
/// is the job's charge only while the job is uncharged, and a download that fails fails the
/// request with its own status, or 502 when nothing answers.
#[tokio::test]
async fn video_content_downloads_the_file_and_charges_the_job_once() {
    let file = StreamUpstream::start([
        Reply::ok("video/mp4", "mp4-bytes"),
        Reply::ok("video/mp4", "mp4-bytes"),
        Reply::status(404, "text/plain", "gone"),
    ])
    .await;
    let poll = |url: String| {
        let body = json!({"status": "done", "video": {"url": url}, "usage": {"cost_in_usd_ticks": 7}});
        Reply::json(body.to_string())
    };
    let served = format!("{}/file.mp4", file.url());
    let upstream = StreamUpstream::start([
        Reply::json(r#"{"request_id":"vid_1"}"#),
        poll(served.clone()),
        poll(served.clone()),
        poll(served),
        poll("http://127.0.0.1:9/file.mp4".into()),
    ])
    .await;
    let xai = XaiExecutor::with_client(wreq::Client::new());
    video_step(&xai, &upstream, Route::Contract, "vid_1", None).await;
    // Whether the download charged the job, else the refusal's status and the start of its text.
    let steps: [Result<bool, (u16, &str)>; 4] = [
        Ok(true),
        Ok(false),
        Err((404, "video content download failed: gone")),
        Err((502, "")),
    ];
    for (i, expected) in steps.into_iter().enumerate() {
        let streams = Streams::new();
        let exchange = exchange(Provider::Xai, &upstream, "grok-imagine-video");
        let ask = foreign(Media::VideoContent, "vid_1");
        let mut held = decoded(&streams, ask);
        let operation = Operation::Media(ask.op);
        let (outcome, records, ..) = run_on(&xai, &streams, &exchange, &mut held, operation, false)
            .await
            .unwrap();
        let charged = usages(&records).iter().any(|record| record["scope"] == "job:vid_1");
        match expected {
            Ok(charge) => {
                outcome.unwrap_or_else(|e| panic!("step {i}: {e:?}"));
                assert_eq!(charged, charge, "step {i}");
            }
            Err((status, text)) => {
                let error = outcome.expect_err("the download fails");
                assert_eq!((error.status, error.scope), (status, FailureScope::Request), "step {i}");
                assert!(String::from_utf8_lossy(&error.body).starts_with(text), "step {i}");
                assert!(
                    records.iter().map(|(event, _)| event.as_str()).eq(["response.start"]),
                    "step {i}: {records:?}"
                );
            }
        }
    }
    assert_eq!(file.requests(), 3);
    assert_eq!(file.captured()[0].header("authorization"), None);
}

/// A public upstream that names a file on a private network: the content request fails without
/// the address in its text or any media records, but charges the job before refusing the file.
#[tokio::test]
async fn video_content_refuses_a_private_address_from_a_public_upstream() {
    let file = StreamUpstream::start([Reply::ok("video/mp4", "mp4-bytes")]).await;
    let poll = |url: String| {
        let body = json!({"status": "done", "video": {"url": url}, "usage": {"cost_in_usd_ticks": 7}});
        Reply::json(body.to_string())
    };
    let upstream = StreamUpstream::start([
        Reply::json(r#"{"request_id":"vid_1"}"#),
        poll("http://127.0.0.9:9/file.mp4".into()),
        poll(format!("{}/file.mp4", file.url())),
    ])
    .await;
    let loopback = std::net::Ipv4Addr::LOCALHOST;
    let xai = XaiExecutor::with_client(wreq::Client::new()).taking_for_public(loopback.into());
    video_step(&xai, &upstream, Route::Contract, "vid_1", None).await;
    for refused in [true, false] {
        let streams = Streams::new();
        let exchange = exchange(Provider::Xai, &upstream, "grok-imagine-video");
        let ask = foreign(Media::VideoContent, "vid_1");
        let mut held = decoded(&streams, ask);
        let operation = Operation::Media(ask.op);
        let (outcome, records, ..) = run_on(&xai, &streams, &exchange, &mut held, operation, false)
            .await
            .unwrap();
        if refused {
            let error = outcome.expect_err("the address is private");
            assert_eq!((error.status, error.scope), (502, FailureScope::Request));
            assert_eq!(
                String::from_utf8_lossy(&error.body),
                "xAI video response named an address on a private network"
            );
            assert!(
                records
                    .iter()
                    .map(|(event, _)| event.as_str())
                    .eq(["response.start", "usage"]),
                "{records:?}"
            );
            assert_eq!(usages(&records)[0]["scope"], "job:vid_1");
        } else {
            outcome.unwrap();
            assert!(usages(&records).is_empty());
        }
    }
    assert_eq!(file.requests(), 1);
}

/// A video job id belongs to the caller that created it, and the job table is bounded:
/// another caller's poll is not found and a create while the table is full is refused with 503,
/// both before anything is sent.
#[tokio::test]
async fn video_jobs_belong_to_their_caller_and_a_full_table_sends_nothing() {
    let callers = ["sk-client-a", "sk-client-b"];
    // (caller, job, create or poll, refusal status, upstream requests after the step)
    let steps: [(usize, &str, bool, Option<u16>, usize); 6] = [
        (0, "vid_1", true, None, 1),
        (1, "vid_1", false, Some(404), 1),
        (0, "vid_1", false, None, 2),
        (1, "", true, Some(503), 2),
        (0, "", true, Some(503), 2),
        (0, "vid_1", false, None, 3),
    ];
    let upstream = StreamUpstream::start([
        Reply::json(r#"{"request_id":"vid_1"}"#),
        Reply::json(r#"{"status":"pending"}"#),
        Reply::json(r#"{"status":"pending"}"#),
    ])
    .await;
    let xai = XaiExecutor::with_client(wreq::Client::new()).with_job_capacity(1);
    for (i, (who, job, create, refused, sent)) in steps.into_iter().enumerate() {
        let streams = Streams::new();
        let mut exchange = exchange(Provider::Xai, &upstream, "grok-imagine-video");
        exchange.caller.principal = callers[who].into();
        let ask = if create {
            ask(Media::VideoCreate, VIDEO)
        } else {
            foreign(Media::VideoRetrieve, job)
        };
        let mut held = decoded(&streams, ask);
        let operation = Operation::Media(ask.op);
        let (outcome, records, ..) = run_on(&xai, &streams, &exchange, &mut held, operation, false)
            .await
            .unwrap();
        match refused {
            None => outcome.unwrap_or_else(|e| panic!("step {i}: {e:?}")),
            Some(status) => {
                let error = outcome.expect_err("refused");
                assert_eq!((error.status, error.scope), (status, FailureScope::Request), "step {i}");
                assert!(records.is_empty(), "step {i}: nothing published");
            }
        }
        assert_eq!(upstream.requests(), sent, "step {i}");
    }
}

const LARGE_DONE: &str = r#"{"data":[{"url":"https://x/1.png"}],"usage":{"cost_in_usd_ticks":7,"input_tokens":1000000000000000000,"output_tokens":1000000000000000000,"total_tokens":2000000000000000000}}"#;
const DEFERRED: &str = r#"{"model":"image-alias","prompt":"a cat","deferred":true,"storage_options":{"bucket":"b"},"output":{"upload_urls":["https://u/1"]}}"#;

/// A deferred xAI image create (X16) sends its controls and takes a place in the job table before
/// anything is sent, which it shares with video jobs: a full table refuses the next create with
/// 503 and sends nothing. The job is polled on the credential it was created on, and only
/// by its caller as an image job.
#[tokio::test]
async fn deferred_image_creates_take_a_place_and_polls_go_to_the_jobs_credential() {
    let callers = ["sk-client-a", "sk-client-b"];
    let steps = deferred_steps();
    let upstream = StreamUpstream::start([
        Reply::json(r#"{"request_id":"img_1"}"#),
        Reply::status(202, "application/json", r#"{"status":"pending"}"#),
        Reply::json(LARGE_DONE),
        Reply::json(LARGE_DONE),
        Reply::json(LARGE_DONE),
    ])
    .await;
    let executors = ck_provider::Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: ck_provider::OpenAIExecutors {
            xai: XaiExecutor::with_client(wreq::Client::new()).with_job_capacity(1),
            ..Default::default()
        },
        google: Default::default(),
    };
    let xai = &executors.openai.xai;
    for (case, who, ask, refused, sent) in steps {
        let streams = Streams::new();
        let mut exchange = exchange(Provider::Xai, &upstream, "grok-imagine-image");
        exchange.caller.principal = callers[who].into();
        let mut held = decoded(&streams, ask);
        let operation = Operation::Media(ask.op);
        let (outcome, records, ..) = run_on(xai, &streams, &exchange, &mut held, operation, false)
            .await
            .unwrap();
        match refused {
            None => outcome.unwrap_or_else(|e| panic!("{case}: {e:?}")),
            Some(status) => {
                let error = outcome.expect_err("refused");
                assert_eq!((error.status, error.scope), (status, FailureScope::Request), "{case}");
                assert!(records.is_empty(), "{case}: nothing published");
                if case == "a create while the table is full" {
                    let body: Value = serde_json::from_slice(&error.body).unwrap();
                    assert_eq!(body["error"]["code"], "image_jobs_full", "{case}");
                }
            }
        }
        assert_eq!(upstream.requests(), sent, "{case}");
        if case == "a deferred create" {
            let job = records
                .iter()
                .find(|(name, _)| name == "operation")
                .map(|(_, v)| v.clone());
            assert_eq!(
                job.unwrap()["value"],
                json!({"job_id":"img_1","status":"queued"}),
                "{case}"
            );
            let bound = executors
                .image_binding(&exchange.caller, "img_1")
                .expect("the job's binding");
            assert_eq!(bound.credential, exchange.credential.id, "{case}");
            assert_eq!(bound.model, "grok-imagine-image", "{case}");
            assert_eq!(executors.video_binding(&exchange.caller, "img_1"), None, "{case}");
        }
    }
    assert_finished_image_polls(&upstream, xai, callers[0]).await;
    let captured = upstream.captured();
    let sent = sent_body(&captured[0]);
    assert_eq!(sent["deferred"], true);
    assert_eq!(sent["model"], "grok-imagine-image");
    assert_eq!(sent["storage_options"], json!({"bucket":"b"}));
    assert_eq!(sent["output"], json!({"upload_urls":["https://u/1"]}));
    assert_eq!(
        (captured[1].method.as_str(), captured[1].path.as_str()),
        ("GET", "/images/img_1")
    );
}

fn deferred_steps() -> [(&'static str, usize, Ask, Option<u16>, usize); 6] {
    // (case, caller, request, refusal status, upstream requests after the step)
    [
        ("a deferred create", 0, ask(Media::ImageGenerate, DEFERRED), None, 1),
        (
            "a create while the table is full",
            1,
            ask(Media::ImageGenerate, DEFERRED),
            Some(503),
            1,
        ),
        (
            "a video create while the table is full",
            0,
            ask(Media::VideoCreate, VIDEO),
            Some(503),
            1,
        ),
        (
            "another caller's poll",
            1,
            foreign(Media::ImageRetrieve, "img_1"),
            Some(404),
            1,
        ),
        (
            "a video poll of the image job",
            0,
            foreign(Media::VideoRetrieve, "img_1"),
            Some(404),
            1,
        ),
        ("the creator's poll", 0, foreign(Media::ImageRetrieve, "img_1"), None, 2),
    ]
}

async fn assert_finished_image_polls(upstream: &StreamUpstream, xai: &XaiExecutor, caller: &str) {
    // A finished poll's usage is the job's charge only once it is published.
    // (case, the stream holds the usage record, the poll publishes the job's usage)
    let polls = [
        ("a finished poll whose usage record does not fit", false, false),
        ("the next finished poll", true, true),
        ("a later finished poll", true, false),
    ];
    for (case, room, charged) in polls {
        let streams = if room {
            Streams::new()
        } else {
            Streams::with_event_bytes(400)
        };
        let mut exchange = exchange(Provider::Xai, upstream, "grok-imagine-image");
        exchange.caller.principal = caller.into();
        let ask = foreign(Media::ImageRetrieve, "img_1");
        let mut held = decoded(&streams, ask);
        let operation = Operation::Media(ask.op);
        let (outcome, records, ..) = run_on(xai, &streams, &exchange, &mut held, operation, false)
            .await
            .unwrap();
        assert_eq!(outcome.is_ok(), room, "{case}");
        let job = usages(&records).iter().any(|usage| usage["scope"] == "job:img_1");
        assert_eq!(job, charged, "{case}");
    }
}
