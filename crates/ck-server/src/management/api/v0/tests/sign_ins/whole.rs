//! A provider that answers a whole sign-in and the model requests of the account, and what a
//! finished or failed sign-in leaves.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::response::{IntoResponse as _, Response};
use ck_provider::executors::DeviceExecutors;
use sha2::Digest as _;

use super::*;
use crate::testing::token_request::{Proof, is_token_request};

/// What every model of [`Idp`] says.
const ANSWER: &str = "answered by the stand-in";

/// The device providers' executors, where Copilot's requests go to `base` whatever host its
/// account names.
pub(super) fn devices_at(base: &str) -> DeviceExecutors {
    let copilot = ck_provider::copilot::CopilotExecutor::default().with_api_host(base);
    DeviceExecutors {
        copilot,
        ..Default::default()
    }
}

/// What the token endpoint does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Token {
    /// Grants the tokens; a device code is pending on the first poll.
    Grants,
    /// A device code that nobody approves.
    Pends,
    Refuses,
    Expires,
    /// Answers 500 to the first request and grants from then on.
    FailsOnce,
    Broken,
}

/// The answers of one provider.
#[derive(Clone)]
pub(super) struct Script {
    pub token_path: &'static str,
    /// The body of every other path it serves.
    pub answers: Vec<(&'static str, Value)>,
    /// The answer to a device code not yet approved; none for a browser flow.
    pub pending: Option<(u16, Value)>,
    pub granted: Value,
}

pub(super) struct Idp {
    pub base: String,
    asked: Arc<AtomicUsize>,
    /// The `code_challenge` of the sign-in page a browser opened.
    challenge: Arc<Mutex<Option<String>>>,
    /// The `authorization` of each model request.
    sent: Arc<Mutex<Vec<String>>>,
}

impl Idp {
    pub async fn serve(provider: &'static str, script: Script, token: Token) -> Self {
        let asked = Arc::new(AtomicUsize::new(0));
        let challenge = Arc::new(Mutex::new(None::<String>));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (count, opened, captured) = (asked.clone(), challenge.clone(), sent.clone());
        let script = Arc::new(script);
        let app = Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let (count, opened, captured) = (count.clone(), opened.clone(), captured.clone());
                let script = script.clone();
                async move {
                    if uri.path() == script.token_path {
                        let first = count.fetch_add(1, Ordering::SeqCst) == 0;
                        let challenge = opened.lock().unwrap().clone();
                        if !script.is_its_request(provider, challenge.as_deref(), &body) {
                            let refusal = axum::Json(json!({"error": "invalid_request"}));
                            return (StatusCode::BAD_REQUEST, refusal).into_response();
                        }
                        return script.token(token, first);
                    }
                    if let Some((kind, answer)) = model_answer(uri.path()) {
                        let authorization = headers.get(header::AUTHORIZATION);
                        let authorization = authorization.and_then(|value| value.to_str().ok());
                        captured
                            .lock()
                            .unwrap()
                            .push(authorization.unwrap_or_default().to_owned());
                        return ([(header::CONTENT_TYPE, kind)], answer).into_response();
                    }
                    match script.answers.iter().find(|(path, _)| *path == uri.path()) {
                        Some((_, body)) => axum::Json(body.clone()).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            asked,
            challenge,
            sent,
        }
    }

    /// How many requests the token endpoint has had.
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    /// A browser opens the sign-in page at `page`.
    pub fn opened(&self, page: &url::Url) {
        let challenge = page.query_pairs().find(|(name, _)| name == "code_challenge");
        *self.challenge.lock().unwrap() = challenge.map(|(_, value)| value.into_owned());
    }
}

impl Script {
    /// Whether `body` asks for tokens as `provider`'s sign-in does: with the device code these
    /// answers issue, else with the code of the browser tests.
    fn is_its_request(&self, provider: &str, challenge: Option<&str>, body: &[u8]) -> bool {
        let device = self.answers.iter().find_map(|(_, body)| body["device_code"].as_str());
        let proof = match device {
            Some(device) => Proof::DeviceCode(device),
            None => Proof::Code("c", challenge),
        };
        is_token_request(provider, proof, body)
    }

    fn token(&self, token: Token, first: bool) -> Response {
        let (status, body) = match (token, &self.pending) {
            (Token::Broken, _) => return (StatusCode::INTERNAL_SERVER_ERROR, "fake-upstream-detail").into_response(),
            (Token::FailsOnce, _) if first => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "fake-upstream-detail").into_response();
            }
            (Token::Refuses, _) => (400, json!({"error": "access_denied"})),
            (Token::Expires, _) => (400, json!({"error": "expired_token"})),
            (Token::Pends, Some(pending)) => pending.clone(),
            (Token::Grants, Some(pending)) if first => pending.clone(),
            _ => (200, self.granted.clone()),
        };
        (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
    }
}

/// A whole streamed answer of the model endpoint at `path`, with its content type.
fn model_answer(path: &str) -> Option<(&'static str, Vec<u8>)> {
    let events = match path {
        "/v1/messages" => messages_events(),
        "/responses" => responses_events(),
        "/chat/completions" | "/v1/chat/completions" => chat_events(),
        "/v1internal:streamGenerateContent" => vec![json!({"response": {"candidates": [{"index": 0,
            "content": {"role": "model", "parts": [{"text": ANSWER}]}, "finishReason": "STOP"}]}})],
        "/exa.api_server_pb.ApiServerService/GetChatMessage" => {
            return Some(("application/connect+proto", devin_frames()));
        }
        _ => return None,
    };
    let frame = |event: &Value| match event["type"].as_str() {
        Some(kind) => format!("event: {kind}\ndata: {event}\n\n"),
        None => format!("data: {event}\n\n"),
    };
    let stream: String = events.iter().map(frame).collect();
    Some(("text/event-stream", stream.into_bytes()))
}

fn messages_events() -> Vec<Value> {
    vec![
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
            "model": "stand-in", "content": [], "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": ANSWER}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ]
}

fn responses_events() -> Vec<Value> {
    let text = json!({"type": "output_text", "text": ANSWER, "annotations": []});
    let message = json!({"id": "msg_1", "type": "message", "role": "assistant", "status": "completed",
        "content": [text]});
    let response = |status: &str, output: Value| {
        json!({"id": "resp_1", "object": "response", "created_at": 1, "status": status, "model": "stand-in",
            "output": output, "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}})
    };
    vec![
        json!({"type": "response.created", "response": response("in_progress", json!([]))}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1",
            "type": "message", "role": "assistant", "status": "in_progress", "content": []}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0,
            "content_index": 0, "delta": ANSWER}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": message}),
        json!({"type": "response.completed", "response": response("completed", json!([message]))}),
    ]
}

fn chat_events() -> Vec<Value> {
    let chunk = |delta: Value, finish: Value| {
        json!({"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "stand-in",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    vec![
        chunk(json!({"role": "assistant", "content": ANSWER}), Value::Null),
        chunk(json!({}), json!("stop")),
    ]
}

/// A Connect stream of one message, whose text is field 3, and the end of the stream.
fn devin_frames() -> Vec<u8> {
    let mut message = vec![0x1a, u8::try_from(ANSWER.len()).unwrap()];
    message.extend_from_slice(ANSWER.as_bytes());
    let mut frames = Vec::new();
    for (flags, payload) in [(0, message.as_slice()), (2, b"{}".as_slice())] {
        frames.push(flags);
        frames.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        frames.extend_from_slice(payload);
    }
    frames
}

/// The recorded answers `fixture` lists, in their order.
pub(super) fn recorded(fixture: &str) -> Vec<Value> {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let responses = fixture["responses"].as_array().unwrap();
    let body = |reply: &Value| serde_json::from_str(reply["body"].as_str().unwrap()).unwrap();
    responses.iter().map(body).collect()
}

/// The sign-in at `path` once it has ended. It steps a paused clock by seconds, as far as a
/// provider's own expiry.
pub(super) async fn ends(server: &Served, path: &str) -> Value {
    for _ in 0..1000 {
        let (status, now) = server.keyed(Method::GET, path, "").await;
        assert_eq!(status, 200, "{now}");
        if now["status"] != "pending" {
            return now;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("the sign-in does not end");
}

/// A failed sign-in that says `error`, quotes nothing of the provider's and stores nothing.
pub(super) fn assert_failed(server: &Served, ended: &Value, error: &str) {
    assert_eq!(ended["status"], "failed", "{ended}");
    assert_eq!(ended["error"], error, "{ended}");
    assert!(server.stored().is_empty(), "{ended}");
}

/// The sign-in at `path` is cancelled while it waits, and is gone.
pub(super) async fn cancel(server: &Served, path: &str) {
    let (_, now) = server.keyed(Method::GET, path, "").await;
    assert_eq!(now["status"], "pending", "{now}");
    let (status, body) = server.keyed(Method::DELETE, path, "").await;
    assert_eq!((status, body), (200, json!({"cancelled": true})));
    let (status, now) = server.keyed(Method::GET, path, "").await;
    assert_eq!(status, 404, "{now}");
}

/// What one stored account must be.
pub(super) struct Account {
    pub provider: &'static str,
    /// A member of its row in the credential list that names the account.
    pub listed: (&'static str, &'static str),
    /// Members of the stored document.
    pub tokens: Vec<(&'static str, &'static str)>,
}

impl Account {
    /// A completed sign-in: one stored document with the tokens, listed under its account.
    pub async fn assert_signed_in(&self, server: &Served, ended: &Value) {
        assert_eq!(ended["status"], "completed", "{ended}");
        let stored = server.stored();
        assert_eq!(stored.len(), 1, "{}", self.provider);
        let document: Value = serde_json::from_slice(&stored[0].1).unwrap();
        for (member, value) in &self.tokens {
            assert_eq!(document[member], *value, "{} {member}", self.provider);
        }
        let (status, list) = server.keyed(Method::GET, "/admin/v0/credentials", "").await;
        assert_eq!(status, 200, "{list}");
        let rows = list["credentials"].as_array().unwrap();
        let row = rows.iter().find(|row| row["provider"] == self.provider);
        let row = row.unwrap_or_else(|| panic!("no {} credential: {list}", self.provider));
        assert_eq!(row[self.listed.0], self.listed.1, "{row}");
        assert_eq!(row["status"], "active", "{row}");
        for (member, value) in &self.tokens {
            let secret = member.ends_with("token") || *member == "api_key";
            let shown = list.to_string().contains(value);
            assert!(!secret || !shown, "the list shows {member}: {list}");
        }
    }

    /// A client's request for `model` is answered by the account, whose upstream gets `token`.
    /// `idp` stands for that upstream: it is the account's base URL, and its proxy so that
    /// nothing meant for another host leaves.
    pub async fn assert_answers(&self, server: &Served, idp: &Idp, model: &str, token: &str) {
        let store = server.state.rt.store();
        let mut credentials: Vec<_> = store.snapshot().iter().map(|c| (**c).clone()).collect();
        for credential in credentials.iter_mut().filter(|c| c.provider == self.provider) {
            for key in ["base_url", "proxy_url"] {
                credential.attributes.insert(key.into(), idp.base.clone());
            }
        }
        store.reconcile(credentials);
        // The changed account is chosen only once the document it came from is noted again.
        let documents = server.stored().into_iter();
        let read = documents.map(|(path, bytes)| (path, sha2::Sha256::digest(bytes).into()));
        store.note_loaded(&read.collect());

        // The request waits on real sockets, so the clock runs for it.
        tokio::time::resume();
        let asked = json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "hi"}]});
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header("host", "localhost")
            .header(header::AUTHORIZATION, "Bearer fake-client")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))))
            .body(Body::from(asked.to_string()))
            .unwrap();
        let response = server.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        tokio::time::pause();

        let text = String::from_utf8_lossy(&body);
        assert_eq!(status, 200, "{}: {text}", self.provider);
        let chunks = text.lines().filter_map(|line| line.strip_prefix("data: "));
        let said: String = chunks
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(said, ANSWER, "{}: {text}", self.provider);
        assert!(text.ends_with("data: [DONE]\n\n"), "{}: {text}", self.provider);
        let sent = idp.sent.lock().unwrap();
        assert!(
            sent.iter().any(|authorization| authorization.contains(token)),
            "{}: {sent:?}",
            self.provider
        );
    }
}
