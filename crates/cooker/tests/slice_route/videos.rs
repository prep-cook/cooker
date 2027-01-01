//! The video job lifecycle.
use super::stream_resume::{STREAM, get};
use super::*;
use std::io::Write as _;
use std::net::TcpStream;

/// OpenAI's create; xAI's is `NATIVE_CREATE`. Both APIs poll and download at the same paths.
const CREATE: &str = "/v1/videos";
const NATIVE_CREATE: &str = "/v1/videos/generations";
const POLL: &str = "/v1/videos/vid_1";
const FILE_PATH: &str = "/v1/videos/vid_1/content";
const VIDEO: &[u8] = b"0123video-fixture";
const XAI_MODEL: &str = "grok-imagine-video";
const MANAGER: &str = "video-fixture-manager";

fn start(upstream: &Mock, other: &Mock) -> Service {
    start_model(upstream, other, XAI_MODEL)
}

fn start_model(upstream: &Mock, other: &Mock, model: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            r#"server: {{host: 127.0.0.1, port: {port}}}
management: {{secret-key: {MANAGER}}}
observability: {{usage: {{usage-statistics-enabled: true}}}}
access: {{api-keys: [{CLIENT_KEY}, {OTHER_KEY}]}}
routing:
  strategy: round-robin
  providers: {{order: [first, second]}}
api-keys:
  xai:
    - name: first
      base-url: {}
      keys: [{{api-key: {KEY_A}}}]
      models: [{{name: {model}}}]
    - name: second
      base-url: {}
      keys: [{{api-key: {KEY_B}}}]
      models: [{{name: {model}}}]
"#,
            upstream.base_url(),
            other.base_url(),
        )
    });
    service.limit(CLIENT_KEY, 100);
    service.limit(OTHER_KEY, 100);
    service.start();
    service
}

fn request(s: &Service, method: &str, path: &str, key: &str, ct: &str, body: &str) -> Response {
    let mut socket = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(socket, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let (head, body) = http::read_message(&mut socket).unwrap();
    http::parse(head, body)
}

fn get_job(s: &Service, path: &str, key: &str) -> Response {
    request(s, "GET", path, key, "application/json", "")
}

/// A create, a pending poll, then three completed answers.
fn video_upstream(complete: &serde_json::Value) -> Mock {
    Mock::start(vec![
        Reply::Json(200, r#"{"request_id":"vid_1"}"#.into()),
        Reply::Json(200, r#"{"status":"pending","progress":40}"#.into()),
        Reply::Json(200, complete.to_string()),
        Reply::Json(200, complete.to_string()),
        Reply::Json(200, complete.to_string()),
    ])
}

/// Creates the job through OpenAI's API, or xAI's when `native`.
fn assert_create_pins_the_job(s: &Service, upstream: &Mock, native: bool) {
    let (path, body) = if native {
        (NATIVE_CREATE, r#"{"model":"grok-imagine-video","prompt":"waves"}"#)
    } else {
        (CREATE, r#"{"model":"sora-2","prompt":"waves"}"#)
    };
    let create = http::post_to(s.port, path, Some(CLIENT_KEY), &[], body);
    assert_eq!(create.status, 200, "{}", create.body);
    if native {
        assert_eq!(create.json()["request_id"], "vid_1");
    } else {
        assert_eq!(create.json()["status"], "queued");
        assert_eq!(create.json()["id"], "vid_1");
    }
    assert_eq!(upstream_body(&upstream.seen()[0])["model"], XAI_MODEL);
}

fn assert_hidden_from_another_key(s: &Service) {
    for path in [POLL, FILE_PATH] {
        assert_eq!(get_job(s, path, OTHER_KEY).status, 404, "{path}");
    }
}

/// A pending poll, then two concurrent polls that both see the completed job, all in the form of
/// the API that created it.
fn poll_until_done(s: &Service, upstream: &Mock, url: &str, complete: &serde_json::Value, native: bool) {
    let pending = get_job(s, POLL, CLIENT_KEY);
    assert_eq!(pending.status, 200, "{}", pending.body);
    assert_eq!(pending.json()["progress"], 40);
    assert_eq!(pending.json()["status"], if native { "pending" } else { "queued" });
    upstream.rendezvous(4);
    let polls = thread::scope(|scope| {
        let other = scope.spawn(|| get_job(s, POLL, CLIENT_KEY));
        [get_job(s, POLL, CLIENT_KEY), other.join().unwrap()]
    });
    for done in polls {
        assert_eq!(done.status, 200, "{}", done.body);
        if native {
            assert_eq!(done.json(), *complete);
        } else {
            assert_eq!(done.json()["object"], "video");
            assert_eq!(done.json()["video_url"], url);
            assert_eq!(done.json()["status"], "completed");
        }
    }
}

/// The download, and its resume from a byte cursor by the same key only.
fn assert_download_resumes(s: &Service) {
    let file = super::management_http::request(
        s.port,
        "GET",
        FILE_PATH,
        "localhost",
        &[
            ("Authorization", &format!("Bearer {CLIENT_KEY}")),
            ("X-Ck-Stream-Cursor", "v1.b.0"),
        ],
    );
    assert_eq!(file.status, 200, "{}", file.body);
    assert_eq!(file.body.as_bytes(), VIDEO);
    let id = header(&file.head, STREAM).expect("video download has a byte cursor");
    let resumed = get(s, "?after=v1.b.4", Some(CLIENT_KEY), &[(STREAM, &id)]);
    assert_eq!(resumed.status, 200);
    assert_eq!(resumed.body.as_bytes(), &VIDEO[4..]);
    assert_eq!(get(s, "?after=v1.b.4", Some(OTHER_KEY), &[(STREAM, &id)]).status, 410);
}

/// Every send went to the pinned credential; the file fetch carried none.
fn assert_sends_stay_pinned(upstream: &Mock, other: &Mock, files: &Mock) {
    let seen = upstream.seen();
    assert_eq!(seen.len(), 5);
    assert!(
        seen.iter()
            .all(|send| send.auth.as_deref() == Some(&format!("Bearer {KEY_A}")))
    );
    assert!(seen[1..].iter().all(|send| send.path == POLL && send.body.is_empty()));
    assert!(other.seen().is_empty());
    let downloaded = files.seen();
    assert_eq!(downloaded.len(), 1);
    assert_eq!(downloaded[0].path, "/fixture.mp4");
    assert!(downloaded[0].auth.is_none());
}

/// One usage record for the job, holding every charged token.
fn assert_job_charged_once(s: &Service, remaining: u64) {
    let path = "/admin/v0/usage/queue/drain?count=20";
    let queue = request(s, "POST", path, MANAGER, "application/json", "");
    assert_eq!(queue.status, 200, "{}", queue.body);
    let records: Vec<serde_json::Value> = serde_json::from_value(queue.json()["records"].take()).unwrap();
    let job: Vec<_> = records.iter().filter(|row| row["usage_scope"] == "job:vid_1").collect();
    assert_eq!(job.len(), 1, "{records:?}");
    assert_eq!(
        job[0]["tokens"]["total_tokens"].as_u64(),
        (remaining != 100).then_some(100 - remaining)
    );
    assert_eq!(job[0]["endpoint"], "GET /v1/videos/{video_id}");
    assert_eq!(job[0]["target"], "first/grok-imagine-video");
    assert_eq!(job[0]["api_key"], "key-1");
    assert!(
        records
            .iter()
            .filter(|row| row["usage_scope"] != "job:vid_1")
            .all(|row| row["tokens"]["total_tokens"].as_u64().unwrap_or_default() == 0)
    );
}

#[test]
fn video_polls_and_download_pin_and_charge_reported_tokens_once() {
    let total = serde_json::json!({"total_tokens":7,"cost_in_usd_ticks":333});
    for (usage, remaining, native) in [
        (total.clone(), 93, false),
        (total, 93, true),
        (serde_json::json!({"input_tokens":5,"output_tokens":2}), 93, false),
        (serde_json::json!({"cost_in_usd_ticks":333}), 100, true),
    ] {
        let files = Mock::start(vec![Reply::Audio {
            chunks: vec![VIDEO],
            hold_before: None,
            truncate: false,
        }]);
        let url = format!("http://127.0.0.1:{}/fixture.mp4", files.port);
        let complete =
            serde_json::json!({"status":"done","model":XAI_MODEL,"video":{"url":url,"duration":8},"usage":usage});
        let upstream = video_upstream(&complete);
        let other = Mock::start(vec![]);
        let mut s = start(&upstream, &other);
        assert_create_pins_the_job(&s, &upstream, native);
        assert_hidden_from_another_key(&s);
        poll_until_done(&s, &upstream, &url, &complete, native);
        assert_download_resumes(&s);
        assert_sends_stay_pinned(&upstream, &other, &files);
        assert_job_charged_once(&s, remaining);
        assert_eq!(s.remaining(), remaining);
        assert!(s.terminate().success());
    }
}

fn assert_refused_submissions(service: &Service, form: &str) {
    for (path, content_type, body, reason) in [
        (
            "/v1/videos?bad=%z0",
            "application/x-www-form-urlencoded",
            form,
            "invalid URL escape",
        ),
        (CREATE, "application/json", "{", "body must be valid JSON"),
        (CREATE, "application/json", r#"{"model":"unknown"}"#, "not supported"),
        (CREATE, "application/json", "{}", "prompt is required"),
    ] {
        let bad = request(service, "POST", path, CLIENT_KEY, content_type, body);
        assert_eq!(bad.status, 400, "{}", bad.body);
        let reply = bad.json();
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
        assert_eq!(
            reply,
            serde_json::json!({"error": {
                "message": message, "type": "invalid_request_error", "param": null, "code": null
            }})
        );
    }
}

#[test]
fn video_form_and_native_operations_keep_their_endpoint_and_validation() {
    let upstream = Mock::start(
        (0..5)
            .map(|i| Reply::Json(200, format!(r#"{{"request_id":"job_{i}"}}"#)))
            .collect(),
    );
    let other = Mock::start(vec![]);
    let mut s = start(&upstream, &other);
    let submit = |path, ct, body| request(&s, "POST", path, CLIENT_KEY, ct, body);
    let form = "model=sora-2&prompt=some+waves&seconds=5&size=1280x720";
    assert_refused_submissions(&s, form);
    assert!(upstream.seen().is_empty());
    let made = submit(CREATE, "application/x-www-form-urlencoded", form);
    assert_eq!(made.status, 200, "{}", made.body);
    assert_eq!(made.json()["seconds"], "5");
    assert_eq!(made.json()["size"], "1280x720");
    let multipart = concat!(
        "--video-form\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nsora-2\r\n",
        "--video-form\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmore waves\r\n",
        "--video-form--\r\n",
    );
    assert_eq!(
        submit(CREATE, "multipart/form-data; boundary=video-form", multipart).status,
        200
    );
    let edit = "/v1/videos/edits";
    let extend = "/v1/videos/extensions";
    let bad = submit(
        edit,
        "application/json",
        r#"{"prompt":"changes","video":{"url":"https://fixture.invalid/v.mp4"},"duration":5}"#,
    );
    assert_eq!(bad.status, 400, "{}", bad.body);
    assert_eq!(upstream.seen().len(), 2);
    for (i, (path, body)) in [
        (NATIVE_CREATE, r#"{"prompt":"generate"}"#),
        (
            edit,
            r#"{"prompt":"edit","video":{"url":"https://fixture.invalid/v.mp4"}}"#,
        ),
        (
            extend,
            r#"{"prompt":"extend","video":{"url":"https://fixture.invalid/v.mp4"},"duration":4}"#,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = submit(path, "application/json", body);
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
        assert_eq!(answer.json()["request_id"], format!("job_{}", i + 2));
    }
    let seen = upstream.seen();
    assert_eq!(upstream_body(&seen[0])["aspect_ratio"], "16:9");
    assert_eq!(upstream_body(&seen[1])["prompt"], "more waves");
    assert_eq!(
        seen.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
        [NATIVE_CREATE, NATIVE_CREATE, NATIVE_CREATE, edit, extend]
    );
    assert!(other.seen().is_empty());
    assert_eq!(s.remaining(), 100);
    assert!(s.terminate().success());
}

/// xAI offers a lite model beside 1.5, which takes generation requests under its own name.
#[test]
fn the_lite_video_model_is_routed_under_its_own_name() {
    const LITE: &str = "grok-imagine-video-1.5-lite";
    let upstream = Mock::start(
        (0..2)
            .map(|i| Reply::Json(200, format!(r#"{{"request_id":"job_{i}"}}"#)))
            .collect(),
    );
    let other = Mock::start(vec![]);
    let mut s = start_model(&upstream, &other, LITE);
    let body = format!(r#"{{"model":"{LITE}","prompt":"waves"}}"#);
    for path in [CREATE, NATIVE_CREATE] {
        let answer = http::post_to(s.port, path, Some(CLIENT_KEY), &[], &body);
        assert_eq!(answer.status, 200, "{path}: {}", answer.body);
    }
    let seen = upstream.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|send| upstream_body(send)["model"] == LITE));
    assert!(s.terminate().success());
}
