//! An Antigravity login whose account the upstream suspended for breaking its terms of service.

use super::*;

const CLAUDE: &str = "claude-sonnet-4-6";
const GEMINI: &str = "gemini-3-flash";
const COMPACT: &str = "/v1/responses/compact";
const REASON: &str = "account suspended by the upstream for a terms of service violation";
const SUSPENDED: &str = r#"{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION","domain":"cloudcode-pa.googleapis.com"}]}}"#;
const ANSWER: &str = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"fine"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":7},"responseId":"r"},"traceId":"t"}"#;

fn events(payload: &str) -> Answer {
    Answer::Full(
        200,
        vec![("content-type", "text/event-stream".into())],
        format!("data: {payload}\r\n\r\n"),
    )
}

fn model_call(hit: &Hit) -> bool {
    hit.path.contains("enerateContent") || hit.path.contains("countTokens")
}

/// Answers every login but `ya29.a`, which gets `refusal`.
fn upstream(refusal: impl Fn() -> Answer + Send + Sync + 'static) -> Upstream {
    Upstream::start(move |hit| {
        if !model_call(hit) {
            return json_answer(200, r#"{"cloudaicompanionProject":"proj"}"#);
        }
        if hit.key == "ya29.a" {
            return refusal();
        }
        if hit.path.contains("countTokens") {
            return json_answer(200, r#"{"totalTokens":5}"#);
        }
        if hit.path.contains("streamGenerateContent") {
            return events(ANSWER);
        }
        json_answer(200, ANSWER)
    })
}

/// Logins `a`, which is preferred, and `b`.
fn service(up: &Upstream) -> Service {
    let login = |name: &str, priority: u8| {
        json!({"type":"antigravity","access_token":format!("ya29.{name}"),"expired":"2099-01-01T00:00:00Z",
            "project_id":"proj","email":format!("{name}@example.invalid"),"priority":priority,"base_url":up.url})
    };
    start("", &[("a.json", login("a", 9)), ("b.json", login("b", 1))])
}

fn manage(service: &Service, method: &str, path: &str, extra: &str, body: &str) -> Response {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "{method} /admin/v0/credentials{path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {MANAGEMENT_KEY}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        service.port,
        body.len()
    )
    .unwrap();
    let (head, body) = read_message(&mut stream).expect("reply");
    http::parse(head, body)
}

/// What the management API lists for login `a`.
fn listed(service: &Service) -> Value {
    let reply = manage(service, "GET", "", "", "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let all = reply.json()["credentials"].as_array().unwrap().clone();
    all.into_iter().find(|c| c["name"] == "a.json").expect("a.json")
}

fn wait_suspended(service: &Service, case: &str) {
    let deadline = std::time::Instant::now() + WAIT;
    while listed(service)["disabled"] != true {
        assert!(std::time::Instant::now() < deadline, "{case}: {}", listed(service));
        thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(listed(service)["status_message"], REASON, "{case}");
}

/// Switches login `a` as a person does: on what the list last showed, again if it moved on.
fn set_disabled(service: &Service, disabled: bool) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let seen = listed(service)["document_hash"].as_str().map(str::to_owned);
        if let Some(hash) = seen {
            let condition = format!("If-Match: \"{hash}\"\r\n");
            let body = format!(r#"{{"disabled":{disabled}}}"#);
            let reply = manage(service, "PATCH", "/a.json", &condition, &body);
            if reply.status == 200 {
                return;
            }
            assert_eq!(reply.status, 412, "{}", reply.body);
        }
        assert!(std::time::Instant::now() < deadline, "{}", listed(service));
        thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn calls(up: &Upstream) -> Vec<String> {
    up.hits().into_iter().filter(model_call).map(|h| h.key).collect()
}

#[test]
fn a_suspended_login_stays_disabled_over_a_restart_until_a_person_enables_it() {
    let up = upstream(|| json_answer(403, SUSPENDED));
    let mut service = service(&up);
    let reply = message(&service, GEMINI, "first");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(calls(&up), ["ya29.a", "ya29.b"]);
    wait_suspended(&service, "running");

    service.terminate();
    service.start();
    wait_suspended(&service, "restarted");
    // Another model: only the disabled state keeps the login out.
    let reply = message(&service, CLAUDE, "second");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(calls(&up), ["ya29.a", "ya29.b", "ya29.b"]);

    // The second time without a restart in between, which would drop the cooldowns.
    for turn in ["third", "fourth"] {
        let before = calls(&up).len();
        set_disabled(&service, false);
        let now = listed(&service);
        assert_eq!(now["disabled"], false, "{now}");
        assert_ne!(now["status_message"], REASON);
        assert_eq!(message(&service, GEMINI, turn).status, 200);
        assert_eq!(calls(&up)[before..], ["ya29.a", "ya29.b"], "{turn}: tried again");
        wait_suspended(&service, turn);
    }

    // A person's own disable later on does not keep the old reason.
    set_disabled(&service, false);
    set_disabled(&service, true);
    assert_eq!(listed(&service)["status_message"], "disabled via management API");
}

#[test]
fn every_path_that_uses_a_login_reports_its_suspension() {
    let frame = || events(SUSPENDED);
    let split = || {
        let (head, tail) = SUSPENDED.split_once(r#""details""#).unwrap();
        events(&format!("{head}\r\ndata: \"details\"{tail}"))
    };
    let refused = || json_answer(403, SUSPENDED);
    type Refusal = fn() -> Answer;
    for (case, refusal, path, model, stream) in [
        ("answer to a stream", refused as Refusal, "/v1/messages", GEMINI, true),
        ("frame in a stream", frame, "/v1/messages", GEMINI, true),
        ("frame in a merged stream", frame, "/v1/messages", CLAUDE, false),
        ("split frame in a merged stream", split, "/v1/messages", CLAUDE, false),
        ("compaction", refused, COMPACT, GEMINI, false),
        ("compaction of a merged model", frame, COMPACT, CLAUDE, false),
        ("token count", refused, "/v1/messages/count_tokens", GEMINI, false),
    ] {
        let up = upstream(refusal);
        let service = service(&up);
        let reply = if path == COMPACT {
            let body = json!({"model":model,"input":"one"}).to_string();
            post_to(service.port, path, Some(CLIENT_KEY), &[], &body)
        } else {
            ask(&service, path, model, stream, "one")
        };
        assert_eq!(reply.status, 200, "{case}: {}", reply.body);
        assert_eq!(calls(&up), ["ya29.a", "ya29.b"], "{case}");
        wait_suspended(&service, case);
    }
}

#[test]
fn another_403_only_cools_the_login() {
    for (case, status, body) in [
        ("status", 400, SUSPENDED.to_owned()),
        (
            "error status",
            403,
            SUSPENDED.replace("PERMISSION_DENIED", "FAILED_PRECONDITION"),
        ),
        ("reason", 403, SUSPENDED.replace("\"TOS_VIOLATION\"", "\"OTHER\"")),
        ("detail type", 403, SUSPENDED.replace("rpc.ErrorInfo", "rpc.Help")),
        (
            "only in the message",
            403,
            r#"{"error":{"code":403,"message":"ErrorInfo TOS_VIOLATION","status":"PERMISSION_DENIED"}}"#.to_owned(),
        ),
    ] {
        let up = upstream(move || json_answer(status, &body));
        let service = service(&up);
        let reply = message(&service, GEMINI, "one");
        if status == 403 {
            assert_eq!(reply.status, 200, "{case}: {}", reply.body);
        }
        // Longer than the disabling takes in the other tests.
        thread::sleep(std::time::Duration::from_millis(500));
        let now = listed(&service);
        assert_eq!(now["disabled"], false, "{case}: {now}");
        if status == 403 {
            assert!(
                now["cooldowns"].as_array().is_some_and(|c| !c.is_empty()),
                "{case}: {now}"
            );
        }
    }
}
