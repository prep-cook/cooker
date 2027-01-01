//! The Images HTTP and usage boundary.
use super::*;

const PATH: &str = "/v1/images/generations";
const IMAGE: &str = r#"{"created":5,"data":[{"b64_json":"AAEC","revised_prompt":"a cat"}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}"#;

fn start(mock: &Mock, extra: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\n{extra}api-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: {}\n      keys: [{{api-key: {KEY_A}}}]\n      models: [{{name: image-upstream, alias: image-public, image: true}}]\n",
            mock.base_url()
        )
    })
    .managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    service
}

#[test]
fn image_generation_uses_the_image_operation_and_settles_reported_usage_once() {
    let upstream = Mock::start(vec![Reply::Json(200, IMAGE.into())]);
    let mut service = start(&upstream, "");
    let reply = http::post_to(
        service.port,
        PATH,
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"image-public","prompt":" a cat ","size":"1024x1024"}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(header(&reply.head, "content-type").as_deref(), Some("application/json"));
    assert_eq!(reply.json()["data"][0]["b64_json"], "AAEC");
    let seen = upstream.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, PATH);
    let sent = upstream_body(&seen[0]);
    assert_eq!(sent["model"], "image-upstream");
    assert_eq!(sent["prompt"], "a cat");
    assert_eq!(sent["size"], "1024x1024");
    assert!(sent.get("messages").is_none());
    assert_eq!(service.remaining(), 93);
    assert!(service.terminate().success());
}

#[test]
fn image_edit_json_preserves_references_and_settles_once() {
    let upstream = Mock::start(vec![Reply::Json(200, IMAGE.into())]);
    let mut service = start(&upstream, "");
    let path = "/v1/images/edits";
    let reply = http::post_to(
        service.port,
        path,
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"image-public","prompt":" edit this ","images":["https://images.invalid/one",{"image_url":{"url":"https://images.invalid/two"}}],"mask":{"image_url":"https://images.invalid/mask"}}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(header(&reply.head, "content-type").as_deref(), Some("application/json"));
    assert_eq!(reply.json()["data"][0]["b64_json"], "AAEC");
    let seen = upstream.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, path);
    let sent = upstream_body(&seen[0]);
    assert_eq!(sent["model"], "image-upstream");
    assert_eq!(sent["prompt"], "edit this");
    assert_eq!(sent["images"][0]["image_url"], "https://images.invalid/one");
    assert_eq!(sent["images"][1]["image_url"], "https://images.invalid/two");
    assert_eq!(sent["mask"]["image_url"], "https://images.invalid/mask");
    assert_eq!(service.remaining(), 93);
    assert!(service.terminate().success());
}

fn edit_form(port: u16, content_type: &str, body: &str) -> Response {
    use std::io::Write as _;
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(stream, "POST /v1/images/edits HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {CLIENT_KEY}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let (head, body) = http::read_message(&mut stream).unwrap();
    http::parse(head, body)
}

#[test]
fn image_edit_multipart_preserves_files_and_refuses_invalid_forms() {
    const EDIT: &str = "multipart/form-data; boundary=edit-fixture";
    const FIELDS: &str = concat!(
        "--edit-fixture\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nimage-public\r\n",
        "--edit-fixture\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n edit photo \r\n",
    );
    const FILES: &str = concat!(
        "--edit-fixture\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"image.png\"\r\nContent-Type: image/png\r\n\r\nabc\r\n",
        "--edit-fixture\r\nContent-Disposition: form-data; name=\"mask\"; filename=\"mask.png\"\r\nContent-Type: image/png\r\n\r\nxyz\r\n",
    );
    const END: &str = "--edit-fixture--\r\n";
    let upstream = Mock::start(vec![Reply::Json(200, IMAGE.into())]);
    let mut service = start(&upstream, "");
    for (content_type, body, message) in [
        ("text/plain", "", "unsupported Content-Type"),
        ("multipart/form-data", "", "no multipart boundary"),
        (EDIT, &format!("{FIELDS}{END}"), "image is required"),
        (EDIT, &format!("{FILES}{END}"), "prompt is required"),
    ] {
        let reply = edit_form(service.port, content_type, body);
        assert_eq!(reply.status, 400, "{content_type}: {}", reply.body);
        assert!(reply.body.contains(message), "{}", reply.body);
    }
    assert!(upstream.seen().is_empty());
    let reply = edit_form(service.port, EDIT, &format!("{FIELDS}{FILES}{END}"));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["data"][0]["b64_json"], "AAEC");
    let calls = upstream.seen();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/images/edits");
    let body = &calls[0].body;
    let boundary = body.lines().next().unwrap().strip_prefix("--").unwrap();
    let sent = ck_provider::multipart::read_form(body.as_bytes(), boundary).unwrap();
    assert_eq!(sent.value("model"), "image-upstream");
    assert_eq!(sent.value("prompt").trim(), "edit photo");
    let images = [sent.files("image"), sent.files("image[]")].concat();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].body, b"abc");
    assert_eq!(sent.files("mask")[0].body, b"xyz");
    assert_eq!(service.remaining(), 93);
    assert!(service.terminate().success());
}

#[test]
fn xai_image_events_resume_at_the_cursor_without_another_send_or_debit() {
    use super::stream_resume::{STREAM, get};
    let mock = Mock::start(vec![Reply::Json(200,
        r#"{"created":1700000001,"data":[{"b64_json":"QUJD"},{"url":"https://img.invalid/2.png"}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}"#.into())]);
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\naccess: {{api-keys: [{CLIENT_KEY}, {OTHER_KEY}]}}\napi-keys:\n  xai:\n    - base-url: {}\n      keys: [{{api-key: sk-fixture-xai}}]\n      models: [{{name: grok-imagine-image}}]\n",
            mock.base_url()
        )
    })
    .managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    let live = http::post_to(
        service.port,
        PATH,
        Some(CLIENT_KEY),
        &[("X-Ck-Stream-Cursor", "v1.e.0")],
        r#"{"model":"grok-imagine-image","prompt":"make two images","stream":true}"#,
    );
    assert_eq!(live.status, 200, "{}", live.body);
    assert_eq!(header(&live.head, "content-type").as_deref(), Some("text/event-stream"));
    assert_eq!(
        live.body.matches("event: image_generation.completed").count(),
        2,
        "{}",
        live.body
    );
    assert!(live.body.contains(r#""b64_json":"QUJD""#), "{}", live.body);
    let stream = header(&live.head, STREAM).unwrap();
    let frames: Vec<_> = live.body.split_inclusive("\n\n").collect();
    let resume = |cursor, key| get(&service, cursor, Some(key), &[(STREAM, &stream)]);
    let suffix = resume("?after=v1.e.1", CLIENT_KEY);
    assert_eq!(suffix.status, 200, "{}", suffix.body);
    assert_eq!(suffix.body, frames[1..].concat());
    assert_eq!(resume("?after=v1.b.3", CLIENT_KEY).status, 400);
    assert_eq!(resume("?after=v1.e.1", OTHER_KEY).status, 410);
    let calls = mock.seen();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, PATH);
    assert_eq!(service.remaining(), 93);
    assert!(service.terminate().success());
}

const POLL: &str = "/v1/images/img_1";
const XAI: &str = "grok-imagine-image";
const MANAGER: &str = "image-fixture-manager";
const PENDING: &str = r#"{"status":"pending","progress":50}"#;
const FAILED: &str = r#"{"error":{"code":"internal_error","message":"failed"}}"#;

fn deferred_service(a: &Mock, b: &Mock, model: Option<&str>, flags: &str) -> Service {
    let mut s = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        let accounts = model.map_or_else(String::new, |model| format!(
            "api-keys:\n  xai:\n    - name: first\n      base-url: {}\n      keys: [{{api-key: {KEY_A}}}]\n      models: [{{name: {model}}}]\n    - name: second\n      base-url: {}\n      keys: [{{api-key: {KEY_B}}}]\n      models: [{{name: {model}}}]\n",
            a.base_url(), b.base_url(),
        ));
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGER}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{api-keys: [{CLIENT_KEY}, {OTHER_KEY}]}}\nrouting: {{providers: {{order: [first, second]}}}}\n{flags}{accounts}",
        )
    });
    s.limit(CLIENT_KEY, 100);
    s.limit(OTHER_KEY, 100);
    s.start();
    s
}

fn poll_get(s: &Service, path: &str, key: &str) -> Response {
    use std::io::Write as _;
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let (head, body) = http::read_message(&mut socket).unwrap();
    http::parse(head, body)
}

fn create_job(s: &Service) {
    let response = http::post_to(
        s.port,
        PATH,
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"grok-imagine-image","prompt":"a cat","deferred":true}"#,
    );
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.json(), json!({"request_id":"img_1"}));
}

#[test]
fn deferred_image_poll_enforces_owner_and_replays_pending_without_a_send() {
    use super::stream_resume::{STREAM, get};
    let a = Mock::start(vec![
        Reply::Json(200, r#"{"request_id":"img_1"}"#.into()),
        Reply::Json(202, PENDING.into()),
        Reply::Json(200, FAILED.into()),
    ]);
    let b = Mock::start(vec![]);
    let mut s = deferred_service(&a, &b, Some(XAI), "");
    create_job(&s);
    let foreign = poll_get(&s, POLL, OTHER_KEY);
    assert_eq!(foreign.status, 404);
    assert_eq!(
        foreign.body,
        r#"{"error":{"message":"Image job 'img_1' does not exist for this API key, or has expired. Create the image again.","type":"invalid_request_error","param":null,"code":null}}"#
    );
    let unknown = poll_get(&s, "/v1/images/no-such-job", CLIENT_KEY);
    assert_eq!(unknown.status, 404);
    assert_eq!(unknown.body, foreign.body.replace("img_1", "no-such-job"));
    assert_eq!(poll_get(&s, POLL, "unknown-key").status, 401);
    assert_eq!((a.seen().len(), b.seen().len()), (1, 0));
    let pending = super::management_http::request(
        s.port,
        "GET",
        POLL,
        "localhost",
        &[
            ("Authorization", &format!("Bearer {CLIENT_KEY}")),
            ("X-Ck-Stream-Cursor", "v1.b.0"),
        ],
    );
    assert_eq!(pending.status, 202, "{}", pending.body);
    assert_eq!(
        pending.json(),
        serde_json::from_str::<serde_json::Value>(PENDING).unwrap()
    );
    let stream = header(&pending.head, STREAM).unwrap();
    let replay = get(&s, "?after=v1.b.0", Some(CLIENT_KEY), &[(STREAM, &stream)]);
    assert_eq!((replay.status, replay.body), (202, pending.body));
    assert_eq!(
        header(&replay.head, "content-type"),
        header(&pending.head, "content-type")
    );
    assert_eq!(
        get(&s, "?after=v1.b.0", Some(OTHER_KEY), &[(STREAM, &stream)]).status,
        410
    );
    assert_eq!((a.seen().len(), b.seen().len()), (2, 0));
    let failed = poll_get(&s, POLL, CLIENT_KEY);
    assert_eq!(failed.status, 200);
    assert_eq!(failed.body, FAILED);
    let sent = a.seen();
    assert_eq!(sent.len(), 3);
    assert!(
        sent[1..].iter().all(|row| row.path == POLL
            && row.body.is_empty()
            && row.auth.as_deref() == Some(&format!("Bearer {KEY_A}")))
    );
    assert!(b.seen().is_empty());
    assert_eq!(s.remaining(), 100);
    assert_eq!(s.remaining_of(OTHER_KEY), 100);
    assert!(s.terminate().success());
}

#[test]
fn deferred_image_poll_distinguishes_unknown_model_and_disabled_images() {
    let a = Mock::start(vec![]);
    let b = Mock::start(vec![]);
    for model in [None, Some(XAI)] {
        let mut s = deferred_service(&a, &b, model, "");
        for id in ["%20".to_owned(), "a".repeat(257)] {
            let reply = poll_get(&s, &format!("/v1/images/{id}"), CLIENT_KEY);
            assert_eq!(reply.status, 400);
            assert_eq!(
                reply.body,
                r#"{"error":{"message":"Invalid request: invalid protocol schema","type":"invalid_request_error","param":null,"code":null}}"#
            );
        }
        assert!(s.terminate().success());
    }
    let mut missing = deferred_service(&a, &b, None, "");
    let reply = poll_get(&missing, POLL, CLIENT_KEY);
    assert_eq!(reply.status, 404);
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"unknown provider for model grok-imagine-image","type":"invalid_request_error","param":null,"code":"model_not_found"}}"#
    );
    assert!(missing.terminate().success());
    let mut disabled = deferred_service(&a, &b, Some(XAI), "multimedia: {disable-image-generation: true}\n");
    let reply = poll_get(&disabled, POLL, CLIENT_KEY);
    assert_eq!(reply.status, 404);
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"Image generation is turned off on this server.","type":"invalid_request_error","param":null,"code":null}}"#
    );
    assert!(disabled.terminate().success());
    assert_eq!((a.seen().len(), b.seen().len()), (0, 0));
}

fn completed(usage: &serde_json::Value) -> Reply {
    Reply::Json(
        200,
        json!({"data":[{"url":"https://images.invalid/result.png"}],"usage":usage}).to_string(),
    )
}

#[test]
fn deferred_image_first_report_claims_the_named_usage_and_only_token_debit() {
    for (usage, total) in [
        (json!({"total_tokens":7}), Some(7)),
        (json!({"input_tokens":5,"output_tokens":2}), Some(7)),
        (json!({"cost_in_usd_ticks":333}), None),
    ] {
        let a = Mock::start(vec![
            Reply::Json(200, r#"{"request_id":"img_1"}"#.into()),
            completed(&usage),
            completed(&usage),
            completed(&json!({"total_tokens":99})),
        ]);
        let b = Mock::start(vec![]);
        let mut s = deferred_service(&a, &b, Some(XAI), "");
        create_job(&s);
        a.rendezvous(3);
        let replies = thread::scope(|scope| {
            let first = scope.spawn(|| poll_get(&s, POLL, CLIENT_KEY));
            [poll_get(&s, POLL, CLIENT_KEY), first.join().unwrap()]
        });
        assert!(
            replies
                .iter()
                .all(|reply| reply.status == 200
                    && reply.json()["data"][0]["url"] == "https://images.invalid/result.png")
        );
        let with_usage: Vec<_> = replies
            .iter()
            .map(Response::json)
            .filter(|v| v.get("usage").is_some())
            .collect();
        assert_eq!(with_usage.len(), 1, "{with_usage:?}");
        assert_eq!(with_usage[0]["usage"], usage);
        let repeated = poll_get(&s, POLL, CLIENT_KEY);
        assert_eq!(repeated.status, 200, "{}", repeated.body);
        assert!(repeated.json().get("usage").is_none());
        assert_eq!((a.seen().len(), b.seen().len()), (4, 0));
        let path = "/admin/v0/usage/queue/drain?count=20";
        let queue = http::post_to(s.port, path, Some(MANAGER), &[], "");
        assert_eq!(queue.status, 200, "{}", queue.body);
        let rows: Vec<serde_json::Value> = serde_json::from_value(queue.json()["records"].take()).unwrap();
        let job: Vec<_> = rows.iter().filter(|row| row["usage_scope"] == "job:img_1").collect();
        assert_eq!(job.len(), 1, "{rows:?}");
        assert_eq!(job[0]["tokens"]["total_tokens"].as_u64(), total);
        assert_eq!(job[0]["endpoint"], "GET /v1/images/{request_id}");
        assert_eq!(job[0]["target"], "first/grok-imagine-image");
        assert_eq!(job[0]["api_key"], "key-1");
        let attempts: Vec<_> = rows.iter().filter(|row| row["usage_scope"] != "job:img_1").collect();
        assert_eq!(attempts.len(), 4, "{rows:?}");
        assert!(
            attempts
                .iter()
                .all(|row| row["tokens"]["total_tokens"].as_u64().is_none())
        );
        assert_eq!(s.remaining(), 100 - total.unwrap_or_default());
        assert!(s.terminate().success());
    }
}

/// A client key with a limit of 10,000 tokens and one Codex account. A Codex model under an
/// xAI image name is served by the `image_generation` tool, not by an Images endpoint;
/// `painter` is a text model.
pub(super) fn tool_service(mock: &Mock, keys: &str) -> Service {
    tool_service_with(mock, keys, "")
}

/// [`tool_service`] with the lines `extra` in its configuration.
pub(super) fn tool_service_with(mock: &Mock, keys: &str, extra: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGER}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\napi-keys:\n  codex:\n    - name: codex-1\n      base-url: {}\n      models: [{{name: gpt-5.5, alias: {XAI}}}, {{name: gpt-5.4, alias: painter}}]\n      keys: [{keys}]\n{extra}",
            mock.base_url()
        )
    });
    service.limit(CLIENT_KEY, 10_000);
    service.start();
    service
}

/// A Codex response of the image tool: 11 tokens of the model and 1,106 of the tool.
pub(super) fn tool_response(status: &str) -> serde_json::Value {
    json!({"created_at":5,"status":status,"tools":[{"type":"image_generation","model":"gpt-image-2"}],
        "usage":{"input_tokens":5,"output_tokens":6,"total_tokens":11},
        "tool_usage":{"image_gen":{"input_tokens":50,"output_tokens":1056,"total_tokens":1106}}})
}

/// The tool's events up to a finished image, then `last`.
fn tool_events(last: &serde_json::Value) -> Reply {
    Reply::Sse {
        events: vec![
            json!({"type":"response.created","response":{"created_at":5}}).to_string(),
            json!({"type":"response.output_item.done","item":{"type":"image_generation_call","status":"completed","result":"AAEC"}})
                .to_string(),
            last.to_string(),
        ],
        hold_before: None,
        truncate: false,
    }
}

fn tool_completed() -> Reply {
    tool_events(&json!({"type":"response.completed","response":tool_response("completed")}))
}

fn draw(service: &Service) -> Response {
    let body = json!({"model":XAI,"prompt":"a cat"}).to_string();
    http::post_to(service.port, PATH, Some(CLIENT_KEY), &[], &body)
}

/// The scope and total of every usage record, sorted.
pub(super) fn record_totals(service: &Service) -> Vec<(String, Option<u64>)> {
    let path = "/admin/v0/usage/queue/drain?count=20";
    let queue = http::post_to(service.port, path, Some(MANAGER), &[], "");
    assert_eq!(queue.status, 200, "{}", queue.body);
    let mut rows: Vec<_> = queue.json()["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let scope = row["usage_scope"].as_str().unwrap_or_default();
            (scope.to_owned(), row["tokens"]["total_tokens"].as_u64())
        })
        .collect();
    rows.sort();
    rows
}

pub(super) fn model_and_tool() -> Vec<(String, Option<u64>)> {
    vec![(String::new(), Some(11)), ("tool:gpt-image-2".to_owned(), Some(1106))]
}

#[test]
fn an_image_tool_request_is_charged_once_for_the_model_and_the_tool() {
    let mock = Mock::start(vec![tool_completed()]);
    let mut service = tool_service(&mock, "{api-key: sk-fixture-1}");
    let reply = draw(&service);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["data"][0]["b64_json"], "AAEC");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/responses");
    assert_eq!(record_totals(&service), model_and_tool());
    let lines = attempts(&service, 1);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(number(&lines[0], "charged"), 1117);
    assert_eq!(service.remaining(), 10_000 - 1117);
    assert!(service.terminate().success());
}

#[test]
fn an_image_tool_report_without_a_total_counts_its_input_and_output() {
    let mut response = tool_response("completed");
    response["tool_usage"]["image_gen"] = json!({"input_tokens":50,"output_tokens":1056});
    let mock = Mock::start(vec![tool_events(
        &json!({"type":"response.completed","response":response}),
    )]);
    let mut service = tool_service(&mock, "{api-key: sk-fixture-1}");
    assert_eq!(draw(&service).status, 200);
    assert_eq!(record_totals(&service), model_and_tool());
    assert_eq!(service.remaining(), 10_000 - 1117);
    assert!(service.terminate().success());
}

#[test]
fn a_failed_image_that_reported_usage_is_charged_and_answers_as_before() {
    let error = json!({"code":"server_error","message":"failed"});
    let mut failed = tool_response("failed");
    failed["error"] = error.clone();
    let mut top_level = tool_response("failed");
    top_level["type"] = json!("error");
    top_level["error"] = error.clone();
    for (reported, silent) in [
        (
            json!({"type":"response.failed","response":failed}),
            json!({"type":"response.failed","response":{"status":"failed","error":error}}),
        ),
        (
            json!({"type":"response.incomplete","response":tool_response("incomplete")}),
            json!({"type":"response.incomplete","response":{"status":"incomplete"}}),
        ),
        (top_level, json!({"type":"error","error":error})),
    ] {
        let answer = |last: &serde_json::Value, rows: &[(String, Option<u64>)], charge: u64| {
            let mock = Mock::start(vec![tool_events(last)]);
            let mut service = tool_service(&mock, "{api-key: sk-fixture-1}");
            let reply = draw(&service);
            assert_eq!(mock.seen().len(), 1, "{last}");
            assert_eq!(record_totals(&service), rows, "{last}");
            assert_eq!(service.remaining(), 10_000 - charge, "{last}");
            assert!(service.terminate().success());
            (reply.status, reply.body)
        };
        let before = answer(&silent, &[(String::new(), None)], 0);
        assert_eq!(before.0, 502, "{}", before.1);
        assert_eq!(answer(&reported, &model_and_tool(), 1117), before);
    }
}

#[test]
fn an_image_attempt_after_a_failed_one_is_charged_on_its_own() {
    let incomplete = json!({"type":"response.incomplete","response":tool_response("incomplete")});
    let mock = Mock::start(vec![tool_events(&incomplete), tool_completed()]);
    let mut service = tool_service(&mock, "{api-key: sk-fixture-1}, {api-key: sk-fixture-2}");
    let reply = draw(&service);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(mock.seen().len(), 2);
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [1117, 1117], "{lines:?}");
    assert_eq!(service.remaining(), 10_000 - 2 * 1117);
    assert!(service.terminate().success());
}

/// The upstream of a limited key is read on after its client left.
#[test]
fn a_cancelled_image_request_is_charged_only_for_reported_usage() {
    let nothing = json!({"type":"response.in_progress","response":{}});
    let completed = json!({"type":"response.completed","response":tool_response("completed")});
    for (last, charge) in [(nothing, 0), (completed, 1117)] {
        let mut events = tool_events(&last);
        let Reply::Sse { hold_before, .. } = &mut events else {
            unreachable!()
        };
        *hold_before = Some(1);
        let mock = Mock::start(vec![events]);
        let mut service = tool_service(&mock, "{api-key: sk-fixture-1}");
        let body = json!({"model":XAI,"prompt":"a cat"}).to_string();
        let mut client = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        std::io::Write::write_all(
            &mut client,
            format!(
                "POST {PATH} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {CLIENT_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .unwrap();
        mock.wait_for_requests(1);
        drop(client);
        // The gateway sees the closed connection before the upstream goes on.
        thread::sleep(Duration::from_millis(200));
        mock.release();
        let lines = attempts(&service, 1);
        assert_eq!(charges(&lines), [charge], "{lines:?}");
        assert_eq!(service.remaining(), 10_000 - charge);
        assert!(service.terminate().success());
    }
}
