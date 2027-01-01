use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::codex_bootstrap::WHOLE;
use super::stream_upstream::{Reply, StreamUpstream};
use super::{Config, Runtime};

const CODEX_REFUSAL: &str = r#"{"error":{"code":"invalid_encrypted_content","type":"invalid_request_error","message":"The encrypted content for item rs_old could not be verified. Reason: Encrypted content could not be decrypted or parsed."}}"#;
const XAI_MESSAGE: &str = "Could not decrypt the provided encrypted_content. Ensure the value is the unmodified encrypted_content from a previous response.";
const CODEX_MODEL: &str = "gpt-5.5";
const XAI_MODEL: &str = "grok-4.6";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
enum Provider {
    Codex,
    Xai,
}

impl Provider {
    fn model(self) -> &'static str {
        match self {
            Self::Codex => CODEX_MODEL,
            Self::Xai => XAI_MODEL,
        }
    }

    fn refusal(self) -> String {
        match self {
            Self::Codex => CODEX_REFUSAL.to_owned(),
            Self::Xai => json!({"code":"invalid-argument","error":XAI_MESSAGE}).to_string(),
        }
    }

    fn input(self, stream: bool, reasoning: bool, compaction: bool) -> Value {
        let mut input = vec![json!({"role":"user","content":"hello"})];
        if reasoning {
            input.push(json!({"type":"reasoning","summary":[{"type":"summary_text","text":"old thought"}]}));
        }
        if compaction {
            input.push(json!({"type":"compaction","id":"cmp_old","encrypted_content":self.blob()}));
        }
        input.push(json!({"role":"user","content":"continue"}));
        json!({"model":self.model(),"stream":stream,"input":input,"prompt_cache_key":"recover-test"})
    }

    fn blob(self) -> &'static str {
        match self {
            Self::Codex => {
                "gAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            }
            // An opaque test fixture already used to exercise replay.
            Self::Xai => {
                "TKwE++a7qP4CXIXITJIj2DYyQCSyR3JuUSrOe758M0CwwzrC2cbGVuOaEQaBqIrN6dvHWTX7FJ0iqroON2AsUyUnrtPc/TZpMRjPoWUeMN4m8PpoZ7WEOcq9ouGU9GXp1dV2okgnwdVvFfliii45xpY2Vr+czC4aqEgQFOmfOkP/1/2QzRooWeLd0i2AVLOOckBWoRQ1jCCa1racBhwpsfYf7Ax5lb393La7xuA7EJm6/n9nslYW3GJXW4GKnsKysoL7Ml0tLwoN1m+lBumus/5uivtkjccC5s5Jrf6Q41NADO7Q4yeiDfkUs7Ro4NVGD/ehf4+8qBtI28X3Gx54Fw"
            }
        }
    }

    async fn runtime(self, url: &str, sockets: bool) -> Arc<Runtime> {
        self.runtime_with(url, sockets, "").await
    }

    async fn runtime_with(self, url: &str, sockets: bool, request_config: &str) -> Arc<Runtime> {
        let requests = format!("requests:\n  upstream-timeouts: {{header-seconds: 1}}\n{request_config}");
        match self {
            Self::Codex => {
                let dir = tempfile::tempdir().unwrap();
                let db = crate::store::credential_store::CredentialDb::initialize(Arc::new(
                    crate::testing::config_store(&dir.path().join("cooker.db")).unwrap(),
                ))
                .unwrap();
                let mut cfg = Config::parse(&format!(
                    "access: {{api-keys: [demo-key]}}\nupstream: {{codex: {{stream-bootstrap-buffering: true}}}}\n{requests}",
                ))
                .unwrap();
                cfg.auth_dir = db.auth_dir();
                let path = cfg.auth_dir.join("codex.json");
                let bytes = br#"{"type":"codex","plan_type":"plus","access_token":"fixture"}"#;
                db.save(&path, bytes).unwrap();
                let mut credential = ck_provider::credentials::from_file(&cfg.auth_dir, &path, bytes)
                    .unwrap()
                    .unwrap();
                credential.attributes.insert("base_url".into(), url.into());
                credential.attributes.insert("websockets".into(), sockets.to_string());
                crate::testing::runtime_with_db(cfg, vec![credential], db)
            }
            Self::Xai => {
                crate::testing::runtime(&format!(
                    "access: {{api-keys: [demo-key]}}\napi-keys:\n  xai:\n    - {{name: mock, base-url: '{url}', keys: [{{api-key: fixture}}], models: [{{name: {XAI_MODEL}}}]}}\n{requests}",
                ))
                .await
            }
        }
    }
}

async fn listen(app: axum::Router) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (addr, tokio::spawn(axum::serve(listener, app).into_future()))
}

async fn post(addr: SocketAddr, path: &str, body: Value) -> (u16, String) {
    let response = wreq::Client::new()
        .post(format!("http://{addr}{path}"))
        .bearer_auth("demo-key")
        .header("session-id", "recover-test")
        .json(&body)
        .timeout(WAIT)
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

fn parsed(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn has_item(body: &Value, kind: &str) -> bool {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["type"] == kind)
}

fn assert_stripped(first: &[u8], second: &[u8]) {
    use ck_provider::json as gj;

    let items = gj::get(first, "input").array();
    let kept: Vec<_> = items
        .iter()
        .filter(|item| item.get("type").str() != "reasoning")
        .map(|item| item.raw())
        .collect();
    assert!(kept.len() < items.len(), "{}", String::from_utf8_lossy(first));
    let expected = gj::try_set_raw(first, "input", gj::join(&kept)).unwrap();
    assert_eq!(String::from_utf8_lossy(second), String::from_utf8_lossy(&expected));
}

fn assert_no_cooldown(rt: &Runtime) {
    for credential in rt.store.snapshot() {
        assert!(
            rt.control
                .selector()
                .upstream()
                .records(&credential.id, &credential.provider, Instant::now(), SystemTime::now())
                .is_empty()
        );
    }
}

#[tokio::test]
async fn reasoning_recover_http_status_streamed_and_buffered() {
    for provider in [Provider::Codex, Provider::Xai] {
        for stream in [false, true] {
            let upstream = StreamUpstream::start([
                Reply::status(400, "application/json", provider.refusal()),
                Reply::sse(WHOLE),
            ])
            .await;
            let rt = provider.runtime(&upstream.url(), false).await;
            let (addr, server) = listen(crate::routes::router(rt.clone())).await;
            let (status, body) = post(addr, "/v1/responses", provider.input(stream, true, false)).await;
            assert_eq!(status, 200, "{provider:?}, stream={stream}: {body}");
            if stream {
                assert_eq!(body.matches("\"delta\":\"whole\"").count(), 1, "{body}");
                assert!(!body.contains("response.failed"), "{body}");
            } else {
                let body = parsed(body.as_bytes());
                assert_eq!(body["output"][0]["content"][0]["text"], "whole");
            }
            let sent = upstream.captured();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].path, sent[1].path);
            assert_eq!(sent[0].header("authorization"), sent[1].header("authorization"));
            assert_stripped(&sent[0].body, &sent[1].body);
            assert_no_cooldown(&rt);
            server.abort();
        }
    }
}

#[tokio::test]
async fn reasoning_recover_never_retries_twice_or_without_safe_input() {
    for provider in [Provider::Codex, Provider::Xai] {
        for (reasoning, compaction, exact_refusal, attempts) in [
            (true, false, true, 2),
            (false, false, true, 1),
            (true, true, true, 1),
            (true, false, false, 1),
        ] {
            let original = if exact_refusal {
                provider.refusal()
            } else {
                match provider {
                    Provider::Codex => CODEX_REFUSAL.replace("invalid_encrypted_content", "invalid_prompt"),
                    Provider::Xai => json!({"code":"invalid-argument","error":"wrong argument"}).to_string(),
                }
            };
            let second = provider.refusal();
            let upstream = StreamUpstream::start([
                Reply::status(400, "application/json", original),
                Reply::status(400, "application/json", second),
            ])
            .await;
            let rt = provider.runtime(&upstream.url(), false).await;
            let (addr, server) = listen(crate::routes::router(rt)).await;
            let (status, body) = post(addr, "/v1/responses", provider.input(false, reasoning, compaction)).await;
            assert_eq!(status, 400, "{provider:?}: {body}");
            let sent = upstream.captured();
            assert!(!sent.is_empty(), "{provider:?}: {body}");
            let first = parsed(&sent[0].body);
            assert_eq!(has_item(&first, "reasoning"), reasoning, "{first}");
            assert_eq!(has_item(&first, "compaction"), compaction, "{first}");
            assert_eq!(sent.len(), attempts, "{provider:?}: {first}; {body}");
            if attempts == 2 {
                assert_stripped(&sent[0].body, &sent[1].body);
            }
            server.abort();
        }
    }
}

fn codex_failure(kind: &str) -> Value {
    let mut error = parsed(CODEX_REFUSAL.as_bytes());
    if kind == "response.failed" {
        let response = json!({"id":"rejected","status":"failed","error":error["error"],
            "usage":{"input_tokens":55,"output_tokens":8,"total_tokens":63}});
        json!({"type":kind,"response":response})
    } else {
        error["type"] = json!(kind);
        error["status"] = json!(400);
        error
    }
}

fn seed_turn(provider: Provider) -> String {
    let mut reasoning = json!({"type":"reasoning","id":"rs_seed","status":"completed","summary":[
        {"type":"summary_text","text":"seed thought"}
    ]});
    reasoning["encrypted_content"] = json!(provider.blob());
    let output = json!([reasoning, {"type":"message","id":"msg_seed","role":"assistant",
        "status":"completed","content":[{"type":"output_text","text":"seed answer"}]}]);
    let created = json!({"type":"response.created","response":{"id":"resp_seed","object":"response",
        "model":provider.model(),"status":"in_progress","output":[]}});
    let completed = json!({"type":"response.completed","response":{"id":"resp_seed","object":"response",
        "model":provider.model(),"status":"completed","output":output}});
    format!("data: {created}\n\ndata: {completed}\n\n")
}

#[tokio::test]
async fn reasoning_recover_clears_replay_even_when_the_resend_fails() {
    for provider in [Provider::Codex, Provider::Xai] {
        let upstream = StreamUpstream::start([
            Reply::sse(seed_turn(provider)),
            Reply::status(400, "application/json", provider.refusal()),
            Reply::status(400, "application/json", provider.refusal()),
            Reply::sse(WHOLE),
        ])
        .await;
        let rt = provider.runtime(&upstream.url(), false).await;
        let (addr, server) = listen(crate::routes::router(rt)).await;
        let messages = json!([{"role":"user","content":"start"}]);
        let history = json!([{"role":"user","content":"start"},{"role":"assistant","content":"seed answer"},
            {"role":"user","content":"continue"}]);
        let request = |items: Value| match provider {
            // The Codex replay store is only for translated Claude requests.
            Provider::Codex => (
                "/v1/messages",
                json!({"model":provider.model(),"max_tokens":128,"messages":items}),
            ),
            Provider::Xai => (
                "/v1/responses",
                json!({"model":provider.model(),"prompt_cache_key":"recover-test","input":items}),
            ),
        };
        for (step, (items, expected)) in [(messages, 200), (history.clone(), 400), (history, 200)]
            .into_iter()
            .enumerate()
        {
            let (path, input) = request(items);
            let (status, body) = post(addr, path, input).await;
            assert_eq!(status, expected, "{provider:?} step {step}: {body}");
        }
        let sent = upstream.captured();
        assert_eq!(sent.len(), 4, "{provider:?}");
        assert_stripped(&sent[1].body, &sent[2].body);
        assert!(!has_item(&parsed(&sent[3].body), "reasoning"), "{provider:?}");
        server.abort();
    }
}

#[tokio::test]
async fn reasoning_recover_codex_resends_the_socket_turn() {
    socket_turn(true).await;
    socket_turn(false).await;
}

async fn socket_turn(reject: bool) {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite;

    let (sent, mut frames) = mpsc::unbounded_channel::<String>();
    let app = axum::Router::new().route(
        "/responses",
        axum::routing::get(move |upgrade: WebSocketUpgrade| {
            let sent = sent.clone();
            async move {
                upgrade.on_upgrade(move |mut socket| async move {
                    let Some(Ok(Message::Text(frame))) = socket.recv().await else {
                        return;
                    };
                    let reasoning = has_item(&parsed(frame.as_bytes()), "reasoning");
                    sent.send(frame.to_string()).unwrap();
                    if reasoning && reject {
                        socket
                            .send(Message::text(codex_failure("error").to_string()))
                            .await
                            .unwrap();
                    } else {
                        for event in WHOLE.lines().filter_map(|line| line.strip_prefix("data: ")) {
                            socket.send(Message::text(event)).await.unwrap();
                        }
                    }
                })
            }
        }),
    );
    let (up, upstream) = listen(app).await;
    let rt = Provider::Codex.runtime(&format!("http://{up}"), true).await;
    let (addr, server) = listen(crate::routes::router(rt.clone())).await;
    let mut client = super::websocket_drain::connect(addr).await;
    let mut input = Provider::Codex.input(true, true, false);
    input["type"] = json!("response.create");
    client
        .send(tungstenite::Message::text(input.to_string()))
        .await
        .unwrap();
    let mut first_event = true;
    loop {
        let event = tokio::time::timeout(WAIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event = parsed(event.to_text().unwrap().as_bytes());
        assert_ne!(event["type"], "error", "{event}");
        if std::mem::take(&mut first_event) {
            assert_eq!(event["type"], "response.created", "{event}");
        }
        if event["type"] == "response.completed" {
            assert_eq!(event["response"]["output"][0]["content"][0]["text"], "whole", "{event}");
            break;
        }
    }
    let first = frames.try_recv().unwrap();
    if reject {
        let second = frames.try_recv().unwrap();
        assert_stripped(first.as_bytes(), second.as_bytes());
    } else {
        assert!(has_item(&parsed(first.as_bytes()), "reasoning"));
    }
    assert!(frames.try_recv().is_err());
    assert_no_cooldown(&rt);
    upstream.abort();
    server.abort();
}

#[tokio::test]
async fn reasoning_recover_codex_buffered_uses_the_second_error() {
    let second = CODEX_REFUSAL.replace("rs_old", "rs_second");
    let upstream = StreamUpstream::start([
        Reply::status(400, "application/json", CODEX_REFUSAL),
        Reply::status(400, "application/json", second),
    ])
    .await;
    let rt = Provider::Codex.runtime(&upstream.url(), false).await;
    let (addr, server) = listen(crate::routes::router(rt)).await;
    let (status, body) = post(addr, "/v1/responses", Provider::Codex.input(false, true, false)).await;
    assert_eq!(status, 400, "{body}");
    let error = &parsed(body.as_bytes())["error"];
    assert_eq!(error["code"], "thinking_signature_invalid", "{error}");
    assert!(error["message"].as_str().unwrap().contains("rs_second"), "{error}");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 2);
    assert_stripped(&sent[0].body, &sent[1].body);
    server.abort();
}

#[tokio::test]
async fn reasoning_recover_http_second_try_shares_the_header_deadline() {
    for provider in [Provider::Codex, Provider::Xai] {
        let refused =
            Reply::status(400, "application/json", provider.refusal()).first_byte_after(Duration::from_millis(600));
        let upstream = StreamUpstream::start([refused.clone(), refused]).await;
        let rt = provider.runtime(&upstream.url(), false).await;
        let (addr, server) = listen(crate::routes::router(rt)).await;
        let (status, body) = post(addr, "/v1/responses", provider.input(false, true, false)).await;
        assert_eq!(status, 504, "{provider:?}: {body}");
        let sent = upstream.captured();
        assert_eq!(sent.len(), 2, "{provider:?}");
        assert_stripped(&sent[0].body, &sent[1].body);
        server.abort();
    }
}

#[tokio::test]
async fn reasoning_recover_http_does_not_remove_output_already_sent() {
    let before_done = WHOLE
        .split("data: {\"type\":\"response.output_item.done\"")
        .next()
        .unwrap();
    for (provider, event, message) in [
        (
            Provider::Codex,
            codex_failure("response.failed"),
            "invalid_encrypted_content",
        ),
        (
            Provider::Xai,
            json!({"type":"error","status":400,"error":{"code":"invalid-argument","message":XAI_MESSAGE}}),
            XAI_MESSAGE,
        ),
    ] {
        let failed = format!("{before_done}data: {event}\n\n");
        let upstream = StreamUpstream::start([
            Reply::sse(failed).throttle(before_done.len(), Duration::from_millis(200)),
            Reply::sse(WHOLE),
        ])
        .await;
        let rt = provider.runtime(&upstream.url(), false).await;
        let (addr, server) = listen(crate::routes::router(rt)).await;
        let (status, body) = post(addr, "/v1/responses", provider.input(true, true, false)).await;
        assert_eq!(status, 200, "{provider:?}: {body}");
        assert!(body.contains("whole") && body.contains(message), "{provider:?}: {body}");
        assert_eq!(upstream.requests(), 1);
        server.abort();
    }
}

#[tokio::test]
async fn reasoning_recover_translated_chat_and_gemini() {
    for provider in [Provider::Codex, Provider::Xai] {
        let refuse = || Reply::status(400, "application/json", provider.refusal());
        let upstream = StreamUpstream::start([refuse(), Reply::sse(WHOLE), refuse(), Reply::sse(WHOLE)]).await;
        // Foreign reasoning is omitted before payload rules. The rule supplies a reasoning
        // item and would put it back if the recovery shaped the request a second time.
        let rule = format!(
            "  payload:\n    override:\n      - models: [{{name: {}}}]\n        params:\n          input.-1: {{type: reasoning, summary: [{{type: summary_text, text: fixture}}]}}\n",
            provider.model()
        );
        let rt = provider.runtime_with(&upstream.url(), false, &rule).await;
        let (addr, server) = listen(crate::routes::router(rt)).await;
        let chat = json!({"model":provider.model(),"messages":[
            {"role":"user","content":"start"},
            {"role":"assistant","content":[{"type":"reasoning_summary","text":"old thought"},{"type":"text","text":"earlier"}]},
            {"role":"user","content":"continue"}
        ]});
        let gemini = json!({"contents":[
            {"role":"user","parts":[{"text":"start"}]},
            {"role":"model","parts":[{"text":"old thought","thought":true},{"text":"earlier"}]},
            {"role":"user","parts":[{"text":"continue"}]}
        ]});
        let path = format!("/v1beta/models/{}:generateContent", provider.model());
        for (path, body) in [("/v1/chat/completions", chat), (path.as_str(), gemini)] {
            let (status, body) = post(addr, path, body).await;
            assert_eq!(
                status,
                200,
                "{provider:?}, {path}: {body}, sent {:?}",
                upstream.captured().iter().map(|r| parsed(&r.body)).collect::<Vec<_>>()
            );
            assert!(body.contains("whole"), "{body}");
        }
        let sent = upstream.captured();
        assert_eq!(sent.len(), 4);
        for request in &sent {
            assert!(!String::from_utf8_lossy(&request.body).contains("old thought"));
        }
        assert_stripped(&sent[0].body, &sent[1].body);
        assert_stripped(&sent[2].body, &sent[3].body);
        server.abort();
    }
}
