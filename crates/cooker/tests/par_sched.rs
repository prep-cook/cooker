//! Scheduling behaviour (soonest reset, attempts, Antigravity credits), asserted against a
//! spawned `cooker` child and loopback upstreams that answer by account key.

use std::io::Write;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

#[path = "par_sched/credits.rs"]
mod credits;
#[allow(dead_code)]
#[path = "slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "slice_chat/mock.rs"]
mod mock;
#[path = "par_sched/routing.rs"]
mod routing;
#[allow(dead_code)]
#[path = "slice_chat/service.rs"]
mod service;
#[path = "par_sched/suspension.rs"]
mod suspension;

use http::{Response, post_to, read_message};
use serde_json::{Value, json};
use service::Service;

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
const CLIENT_KEY: &str = "dummy-control-demo";
const LEGACY_KEY: &str = "dummy-legacy-key";
const UNINITIALIZED_KEY: &str = "dummy-control-other";
const UPSTREAM_KEY: &str = "dummy-upstream-key";
const MANAGEMENT_KEY: &str = "dummy-management-fixture";

/// One upstream request: the account key or token, the request target and the body.
#[derive(Clone, Debug)]
struct Hit {
    key: String,
    path: String,
    body: String,
}

enum Answer {
    Full(u16, Vec<(&'static str, String)>, String),
    /// Response headers and these events, then the connection closes without the last chunk.
    Cut(&'static str),
    /// The connection closes before any response.
    Drop,
}

struct Upstream {
    url: String,
    hits: Arc<Mutex<Vec<Hit>>>,
}

impl Upstream {
    /// Serves `answer`, which sees each request.
    fn start(answer: impl Fn(&Hit) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let (seen, answer) = (hits.clone(), Arc::new(answer));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (seen, answer) = (seen.clone(), answer.clone());
                thread::spawn(move || {
                    let Some((head, body)) = read_message(&mut stream) else {
                        return;
                    };
                    let key = http::header(&head, "x-api-key")
                        .or_else(|| http::header(&head, "authorization"))
                        .unwrap_or_default();
                    let hit = Hit {
                        key: key.trim_start_matches("Bearer ").to_owned(),
                        path: head.split(' ').nth(1).unwrap_or_default().to_owned(),
                        body: String::from_utf8_lossy(&body).into_owned(),
                    };
                    seen.lock().unwrap().push(hit.clone());
                    let _ = stream.write_all(wire(answer(&hit)).as_bytes());
                });
            }
        });
        Self { url, hits }
    }

    fn hits(&self) -> Vec<Hit> {
        self.hits.lock().unwrap().clone()
    }

    fn keys(&self) -> Vec<String> {
        self.hits().into_iter().map(|h| h.key).collect()
    }
}

fn wire(answer: Answer) -> String {
    match answer {
        Answer::Full(status, headers, body) => {
            let headers: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            format!(
                "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        Answer::Cut(events) => format!(
            "HTTP/1.1 200 X\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{events}\r\n",
            events.len()
        ),
        Answer::Drop => String::new(),
    }
}

fn json_answer(status: u16, body: &str) -> Answer {
    Answer::Full(status, vec![("content-type", "application/json".into())], body.into())
}

const MODEL: &str = "claude-sonnet-4-5-20250929";
const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;

/// A started service with control-key admission, a funded quota and the management API.
fn start(tail: &str, documents: &[(&str, Value)]) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\naccess:\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\nquota:\n  directory: {}\n{tail}",
            data.display(),
        )
    });
    service.quota_init(1_000_000);
    if !documents.is_empty() {
        let db_path = service.root.join("cooker.db");
        let (store, _) = cooker::load_config(&db_path, &service.config, cooker::FirstImport::Required).unwrap();
        let db = ck_server::store::credential_store::CredentialDb::initialize(store).unwrap();
        for (name, document) in documents {
            db.save(&db.auth_dir().join(name), &serde_json::to_vec(document).unwrap())
                .unwrap();
        }
    }
    service.start();
    service
}

/// A Messages request for `model` whose first message is unique to `text`.
fn ask(service: &Service, path: &str, model: &str, stream: bool, text: &str) -> Response {
    let body = json!({"model":model,"max_tokens":32,"stream":stream,"messages":[{"role":"user","content":text}]});
    post_to(
        service.port,
        path,
        None,
        &[("x-api-key", CLIENT_KEY), ("anthropic-version", "2023-06-01")],
        &body.to_string(),
    )
}

fn message(service: &Service, model: &str, text: &str) -> Response {
    ask(service, "/v1/messages", model, false, text)
}

const QUOTA: &str = r#"{"error":{"code":429,"message":"You have exhausted your capacity on this model.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"3600s"}]}}"#;
const CREDITS: &str = r#""enabledCreditTypes":["GOOGLE_ONE_AI"]"#;

/// Quota-exhausted until a request asks for Google One AI credits.
fn antigravity(hit: &Hit) -> Answer {
    if hit.path.contains("loadCodeAssist") {
        return json_answer(
            200,
            r#"{"cloudaicompanionProject":"proj-credits","paidTier":{"id":"g1-pro-tier","availableCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"100","minimumCreditAmountForUsage":"1"}]}}"#,
        );
    }
    if !hit.body.contains(CREDITS) {
        return json_answer(429, QUOTA);
    }
    let answer = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"paid with credits"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":7},"modelVersion":"claude-sonnet-4-6","responseId":"msg-credits"},"traceId":"t"}"#;
    Answer::Full(
        200,
        vec![("content-type", "text/event-stream".into())],
        format!("data: {answer}\r\n\r\n"),
    )
}

/// One Antigravity request against `antigravity`: its status and the generate or count requests sent.
fn credits_case(switch: bool, path: &str, model: &str) -> (Response, Vec<Hit>) {
    let up = Upstream::start(antigravity);
    let credential = json!({"type":"antigravity","access_token":"ya29.fake-credits","expired":"2099-01-01T00:00:00Z",
        "project_id":"proj-credits","email":"credits@example.invalid","base_url":up.url});
    let service = start(
        &format!("oauth:\n  providers:\n    antigravity:\n      antigravity-credits: {switch}\n"),
        &[("antigravity-credits.json", credential)],
    );
    let reply = ask(&service, path, model, false, "credits please");
    let hits = up
        .hits()
        .into_iter()
        .filter(|h| h.path.contains("enerateContent") || h.path.contains("countTokens"))
        .collect();
    (reply, hits)
}

/// Old `claude_quota_falls_back_to_credits`.
#[test]
fn antigravity_claude_quota_falls_back_to_credits() {
    let (reply, hits) = credits_case(true, "/v1/messages", "claude-sonnet-4-6");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.contains("paid with credits"), "{}", reply.body);
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(!hits[0].body.contains("enabledCreditTypes"), "{}", hits[0].body);
    assert!(hits[1].body.contains(CREDITS), "{}", hits[1].body);
}

/// Old `gemini_quota_does_not_use_credits`, `credits_switch_off_keeps_the_quota_error` and
/// `token_counts_do_not_use_credits`.
#[test]
fn antigravity_quota_stays_an_error_without_a_credits_fallback() {
    for (switch, path, model) in [
        (true, "/v1/messages", "gemini-3-flash"),
        (false, "/v1/messages", "claude-sonnet-4-6"),
        (true, "/v1/messages/count_tokens", "claude-sonnet-4-6"),
    ] {
        let (reply, hits) = credits_case(switch, path, model);
        assert_eq!(reply.status, 429, "{switch} {path} {model}: {}", reply.body);
        assert_eq!(hits.len(), 1, "{switch} {path} {model}: {hits:?}");
        assert!(!hits[0].body.contains("enabledCreditTypes"), "{}", hits[0].body);
        assert_eq!(
            hits[0].path.contains("countTokens"),
            path.ends_with("count_tokens"),
            "{hits:?}"
        );
    }
}
