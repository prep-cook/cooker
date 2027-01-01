//! Copilot models through the actual router, against a local Copilot and GitHub.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ck_config::Config;
use ck_provider::copilot::CopilotExecutor;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::ServiceExt as _;

use crate::Runtime;
use crate::store::credential_store::CredentialDb;

mod discovery;
mod endpoints;

const MODEL: &str = "copilot/gemini-4-argon";
const CHAT: &str = "/v1/chat/completions";
const HOST: &str = "https://api.individual.githubcopilot.com";
const EXCHANGE: &str = "/copilot_internal/v2/token";

struct Reply {
    status: u16,
    kind: &'static str,
    body: String,
    header: Option<(header::HeaderName, String)>,
    /// Keeps the answer open after its body until this is notified.
    hold: Option<Arc<Notify>>,
}

fn json_reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        kind: "application/json",
        body: body.to_string(),
        header: None,
        hold: None,
    }
}

fn events(body: String) -> Reply {
    Reply {
        status: 200,
        kind: "text/event-stream",
        body,
        header: None,
        hold: None,
    }
}

/// The answer of a working Copilot, in the shape the request asked for.
fn answer(request: &Value) -> Reply {
    // A good answer may carry a null error.
    let head = json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "gemini-4-argon",
        "error": null});
    let with = |mut head: Value, choice: Value| {
        head["choices"] = json!([choice]);
        head
    };
    if request["stream"] != true {
        let message = json!({"role": "assistant", "content": "hello", "reasoning_text": "pondered"});
        let mut body = with(head, json!({"index": 0, "message": message, "finish_reason": "stop"}));
        body["object"] = json!("chat.completion");
        body["usage"] = json!({"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3});
        return json_reply(200, body);
    }
    let delta = |delta: Value, finish: Value| {
        let chunk = with(
            head.clone(),
            json!({"index": 0, "delta": delta, "finish_reason": finish}),
        );
        format!("data: {chunk}\n\n")
    };
    // No `[DONE]`: the finish reason completes the stream.
    events(
        delta(json!({"role": "assistant", "reasoning_text": "pondered"}), Value::Null)
            + &delta(json!({"content": "hello"}), Value::Null)
            + &delta(json!({}), json!("stop")),
    )
}

struct Seen {
    path: String,
    headers: HeaderMap,
    body: Value,
}

struct Server {
    rt: Arc<Runtime>,
    seen: Arc<Mutex<Vec<Seen>>>,
    root: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Server {
    /// A runtime with one Copilot account on `host` whose requests, token exchange included,
    /// are answered by `reply` of the request's number among those to its path.
    async fn new(host: &str, reply: impl Fn(&str, usize, &Value) -> Reply + Send + Sync + 'static) -> Self {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let (log, reply) = (seen.clone(), Arc::new(reply));
        let app = axum::Router::new().fallback(
            move |method: axum::http::Method, uri: axum::http::Uri, headers: HeaderMap, body: Bytes| {
                let (log, reply) = (log.clone(), reply.clone());
                async move {
                    let path = uri.path().to_owned();
                    if path == "/models" {
                        assert_eq!(method, axum::http::Method::GET);
                    }
                    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let number = log.lock().unwrap().iter().filter(|s| s.path == path).count();
                    let answer = reply(&path, number, &body);
                    log.lock().unwrap().push(Seen { path, headers, body });
                    let status = StatusCode::from_u16(answer.status).unwrap();
                    let mut response = (status, [(header::CONTENT_TYPE, answer.kind)], answer.body).into_response();
                    if let Some((name, value)) = answer.header {
                        response.headers_mut().insert(name, value.parse().unwrap());
                    }
                    if let Some(end) = answer.hold {
                        let sent = std::mem::take(response.body_mut()).into_data_stream();
                        // The empty last piece is not sent; it only waits.
                        let waited = futures_util::stream::once(async move {
                            end.notified().await;
                            Ok::<_, axum::Error>(Bytes::new())
                        });
                        *response.body_mut() = Body::from_stream(sent.chain(waited));
                    }
                    response
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = std::env::temp_dir().join(format!("cooker-copilot-chat-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let database = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
        let backend = CredentialDb::initialize(database).unwrap();
        let document = json!({"type": "copilot", "access_token": "fake-token",
            "refresh_token": "fake-github-token", "base_url": host,
            "expired": (chrono::Utc::now() + chrono::TimeDelta::hours(1)).to_rfc3339()});
        let path = backend.auth_dir().join("copilot-7.json");
        backend.save(&path, document.to_string().as_bytes()).unwrap();
        let mut cfg = Config::parse("access:\n  api-keys: [client-key, other-key]\n").unwrap();
        cfg.auth_dir = backend.auth_dir();
        let scanned = backend.scan(&cfg).unwrap();
        let mut rt = crate::testing::runtime_new(cfg, scanned.credentials, backend);
        Arc::get_mut(&mut rt).unwrap().executors.devices.copilot =
            CopilotExecutor::default().with_oauth_host(&base).with_api_host(&base);
        rt.store().note_loaded(&scanned.read);
        Self { rt, seen, root }
    }

    async fn working() -> Self {
        Self::new(HOST, |_, _, body| answer(body)).await
    }

    /// The response to `request`, its body still to be read.
    async fn open(&self, request: Request<Body>) -> Response {
        let app = crate::http::body_limit::layer(&self.rt, crate::router(self.rt.clone()));
        app.oneshot(request).await.unwrap()
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = self.open(request).await;
        (response.status(), text(response).await)
    }

    async fn post_with(&self, path: &str, extra: &[(&str, &str)], body: Value) -> (StatusCode, String) {
        self.send(posted("client-key", path, extra, body)).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, String) {
        self.post_with(path, &[], body).await
    }

    /// The Chat Completions requests Copilot received.
    fn chats(&self) -> Vec<(HeaderMap, Value)> {
        let seen = self.seen.lock().unwrap();
        let chats = seen.iter().filter(|s| s.path == "/chat/completions");
        chats.map(|s| (s.headers.clone(), s.body.clone())).collect()
    }
}

fn posted(key: &str, path: &str, extra: &[(&str, &str)], body: Value) -> Request<Body> {
    let mut request = Request::post(path)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body.to_string())).unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn requests(model: &str, stream: bool) -> [(String, Value); 4] {
    let said = json!([{"role": "user", "content": "hi"}]);

    let gemini = if stream {
        format!("/v1beta/models/{model}:streamGenerateContent?alt=sse")
    } else {
        format!("/v1beta/models/{model}:generateContent")
    };
    [
        (
            CHAT.to_owned(),
            json!({"model": model, "messages": said, "stream": stream}),
        ),
        (
            "/v1/responses".to_owned(),
            json!({"model": model, "input": "hi", "stream": stream}),
        ),
        (
            "/v1/messages".to_owned(),
            json!({"model": model, "messages": said, "stream": stream, "max_tokens": 4096,
                    "thinking": {"type": "enabled", "budget_tokens": 2048}}),
        ),
        (
            gemini,
            json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
        ),
    ]
}

fn chat(content: &str) -> Value {
    json!({"model": MODEL, "messages": [{"role": "user", "content": content}]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_client_protocol_reaches_copilot_streamed_and_not() {
    let server = Server::working().await;
    for stream in [false, true] {
        for (path, body) in requests(MODEL, stream) {
            let (status, reply) = server.post(&path, body).await;
            assert_eq!(status, StatusCode::OK, "{path}: {reply}");
            assert!(reply.contains("hello"), "{path}: {reply}");
            // Copilot's own spelling of reasoning reaches a client of another protocol.
            if path == "/v1/messages" {
                assert!(reply.contains("pondered"), "{reply}");
            }
            let (headers, sent) = server.chats().pop().unwrap();
            assert_eq!(sent["model"], "gemini-4-argon", "{path}");
            // A Gemini client's route, not its body, says whether it streams.
            if !path.starts_with("/v1beta/") {
                assert_eq!(sent["stream"], stream, "{path}");
            }
            assert_eq!(
                sent["stream_options"]["include_usage"] == true,
                sent["stream"] == true,
                "{path}"
            );
            assert_eq!(headers["authorization"], "Bearer fake-token", "{path}");
            assert_eq!(headers["x-initiator"], "user", "{path}");
        }
    }
    assert_eq!(server.chats().len(), 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_loop_is_one_turn_and_its_picture_a_vision_request() {
    let server = Server::working().await;
    let spoofed = [("x-initiator", "agent"), ("x-custom", "planted")];
    let (status, reply) = server.post_with(CHAT, &spoofed, chat("look")).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let image = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}});
    let call = json!({"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}});
    let history = json!({"model": MODEL, "messages": [
        {"role": "user", "content": "look"},
        {"role": "assistant", "tool_calls": [call]},
        {"role": "tool", "tool_call_id": "a", "content": [{"type": "text", "text": "shot"}, image]},
    ]});
    let (status, reply) = server.post(CHAT, history).await;
    assert_eq!(status, StatusCode::OK, "{reply}");

    let chats = server.chats();
    let (first, second) = (&chats[0].0, &chats[1].0);
    assert_eq!(first["x-initiator"], "user");
    assert!(!first.contains_key("x-custom"));
    assert!(!first.contains_key("copilot-vision-request"));
    assert_eq!(second["x-initiator"], "agent");
    assert_eq!(second["x-interaction-type"], "conversation-agent");
    assert_eq!(second["copilot-vision-request"], "true");
    for name in ["x-interaction-id", "x-agent-task-id", "x-client-session-id"] {
        assert_eq!(first[name], second[name], "{name}");
    }
    let messages = &chats[1].1["messages"];
    assert_eq!(messages[2]["content"], "shot");
    assert_eq!(messages[3]["role"], "user");
    assert_eq!(messages[3]["content"][1], image);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_user_turn_and_each_client_key_has_its_own_ids() {
    let server = Server::working().await;
    let asked = json!({"role": "user", "content": "look"});
    let call = json!({"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}});
    let called = json!({"role": "assistant", "tool_calls": [call]});
    let answered = json!({"role": "tool", "tool_call_id": "a", "content": "seen"});
    let next = json!({"role": "user", "content": "more"});
    // Both keys name their session alike.
    let named = [("x-http-session-id", "same-name")];
    for (key, messages) in [
        ("client-key", json!([asked])),
        ("client-key", json!([asked, called, answered])),
        ("client-key", json!([asked, called, answered, next])),
        ("other-key", json!([asked, called, answered])),
    ] {
        let body = json!({"model": MODEL, "messages": messages});
        let (status, reply) = server.send(posted(key, CHAT, &named, body)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    let ids: Vec<_> = server
        .chats()
        .iter()
        .map(|(headers, _)| {
            ["x-interaction-id", "x-agent-task-id", "x-client-session-id"].map(|name| headers[name].clone())
        })
        .collect();
    let [opened, round, later, other] = &ids[..] else {
        panic!("{ids:?}");
    };
    assert_eq!(round, opened);
    assert_ne!(later[0], opened[0]);
    assert_ne!(later[1], opened[1]);
    assert_eq!(later[2], opened[2]);
    for i in 0..3 {
        assert_ne!(other[i], opened[i], "{i}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reasoning_level_is_snapped_and_never_refused() {
    let server = Server::working().await;
    for (model, asked, sent) in [
        (MODEL.to_owned(), Some("xhigh"), json!("high")),
        (MODEL.to_owned(), Some("minimal"), json!("low")),
        (MODEL.to_owned(), Some("ultra"), json!("high")),
        (format!("{MODEL}(low)"), Some("high"), json!("low")),
        (MODEL.to_owned(), None, Value::Null),
    ] {
        let mut body = chat("hi");
        body["model"] = json!(model);
        if let Some(asked) = asked {
            body["reasoning_effort"] = json!(asked);
        }
        let (status, reply) = server.post(CHAT, body).await;
        assert_eq!(status, StatusCode::OK, "{model} {asked:?}: {reply}");
        let upstream = server.chats().pop().unwrap().1;
        assert_eq!(upstream["reasoning_effort"], sent, "{model} {asked:?}");
        assert_eq!(upstream["model"], "gemini-4-argon", "{model}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limit_inside_a_200_is_a_429_that_cools_the_account() {
    for stream in [false, true] {
        let server = Server::new(HOST, move |_, _, _| {
            let error = json!({"error": {"code": "rate_limit_exceeded"}});
            let mut reply = if stream {
                events(format!("data: {error}\n\n"))
            } else {
                json_reply(200, error)
            };
            reply.header = Some((header::RETRY_AFTER, "900".into()));
            reply
        })
        .await;
        let mut body = chat("hi");
        body["stream"] = json!(stream);
        let (status, reply) = server.post(CHAT, body.clone()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{stream}: {reply}");
        let response = server.open(posted("client-key", CHAT, &[], body)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{stream}");
        // Without the upstream's figure the first wait would be a second.
        let wait: u64 = response.headers()[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((890..=900).contains(&wait), "{stream}: {wait}");
        assert_eq!(server.chats().len(), 1, "{stream}: the wait is not over");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_error_inside_a_200_is_a_502() {
    for stream in [false, true] {
        let server = Server::new(HOST, move |_, _, _| {
            let error = json!({"error": {"code": "server_error"}});
            if stream {
                events(format!("data: {error}\n\n"))
            } else {
                json_reply(200, error)
            }
        })
        .await;
        let mut request = chat("hi");
        request["stream"] = json!(stream);
        let (status, reply) = server.post(CHAT, request).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{stream}: {reply}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_cut_after_its_first_delta_ends_in_an_error() {
    let end = Arc::new(Notify::new());
    let held = end.clone();
    let server = Server::new(HOST, move |_, _, _| {
        let choice = json!({"index": 0, "delta": {"content": "partial"}, "finish_reason": null});
        let delta = json!({"id": "c1", "object": "chat.completion.chunk", "created": 1,
            "model": "gemini-4-argon", "choices": [choice]});
        let mut reply = events(format!("data: {delta}\n\n"));
        reply.hold = Some(held.clone());
        reply
    })
    .await;
    let mut body = chat("hi");
    body["stream"] = json!(true);
    // The delta commits the response before the upstream ends without a finish reason.
    let opened = server.open(posted("client-key", CHAT, &[], body));
    let response = tokio::time::timeout(Duration::from_secs(10), opened).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    end.notify_one();
    let reply = text(response).await;
    assert!(reply.contains("partial"), "{reply}");
    assert!(reply.contains(r#"data: {"error":{"#), "{reply}");
    assert!(!reply.contains("[DONE]"), "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_401_renews_the_token_and_is_tried_once_more() {
    let server = Server::new(HOST, |path, number, body| {
        if path == EXCHANGE {
            let expires = chrono::Utc::now().timestamp() + 1800;
            json_reply(200, json!({"token": "fake-new-token", "expires_at": expires}))
        } else if number == 0 {
            json_reply(401, json!({"error": {"message": "expired"}}))
        } else {
            answer(body)
        }
    })
    .await;
    let (status, reply) = server.post(CHAT, chat("hi")).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let tokens: Vec<_> = server.chats().iter().map(|c| c.0["authorization"].clone()).collect();
    assert_eq!(tokens, ["Bearer fake-token", "Bearer fake-new-token"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_leaves_for_no_other_host() {
    // A credential that names another host sends nothing; its token cannot be renewed.
    let evil = "https://api.githubcopilot.com.evil.example";
    let server = Server::new(evil, |path, _, body| {
        if path == EXCHANGE {
            json_reply(500, json!({}))
        } else {
            answer(body)
        }
    })
    .await;
    let (status, reply) = server.post(CHAT, chat("hi")).await;
    assert_ne!(status, StatusCode::OK, "{reply}");
    assert!(server.chats().is_empty());

    // A redirect is not followed, so the other host never sees the token.
    let hits: Arc<Mutex<usize>> = Arc::default();
    let counted = hits.clone();
    let other = axum::Router::new().fallback(move || {
        *counted.lock().unwrap() += 1;
        async { StatusCode::OK }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let elsewhere = format!("http://{}/elsewhere", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, other).await.unwrap() });
    let server = Server::new(HOST, move |_, _, _| {
        let mut reply = json_reply(307, json!({}));
        reply.header = Some((header::LOCATION, elsewhere.clone()));
        reply
    })
    .await;
    let (status, reply) = server.post(CHAT, chat("hi")).await;
    // A transport fault has no status of its own, which the client reads as 500.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{reply}");
    assert_eq!(server.chats().len(), 1);
    assert_eq!(*hits.lock().unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copilot_models_are_listed_under_their_own_names() {
    let server = Server::working().await;
    let request = Request::get("/v1/models")
        .header("authorization", "Bearer client-key")
        .body(Body::empty())
        .unwrap();
    let (status, reply) = server.send(request).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let listed: Value = serde_json::from_str(&reply).unwrap();
    let ids: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(ids.len(), 32, "{ids:?}");
    assert!(ids.iter().all(|id| id.starts_with("copilot/")), "{ids:?}");
}
