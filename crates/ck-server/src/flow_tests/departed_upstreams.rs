//! A client that leaves a streamed answer of a Gemini Interactions, Antigravity or AI Studio
//! upstream: the upstream of a key with a quota is read on for its usage, which is charged once.

use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::Instant;
use wreq::ws::message::Message;

use super::chat_rejection::configured_quota_runtime;
use super::client_leaves::{METERED, PLAIN, assert_client_left, read_request, read_until};
use super::*;
use crate::testing::Counts;

#[path = "departed_upstreams/buffered.rs"]
mod buffered;
#[path = "departed_upstreams/cut_at_limit.rs"]
mod cut_at_limit;

const WAIT: Duration = Duration::from_secs(10);
const SECOND: Duration = Duration::from_secs(1);
/// The tokens of a whole answer, and of its usage so far before its end.
const TOTAL: u64 = 7;
const RUNNING: u64 = 4;

#[derive(Debug, Clone, Copy)]
enum Kind {
    Interactions,
    Antigravity,
    AiStudio,
}

const KINDS: [Kind; 3] = [Kind::Interactions, Kind::Antigravity, Kind::AiStudio];

/// The protocol the client speaks.
#[derive(Debug, Clone, Copy)]
enum Client {
    Chat,
    Responses,
    Claude,
    Gemini,
}

const CLIENTS: [Client; 4] = [Client::Chat, Client::Responses, Client::Claude, Client::Gemini];

impl Client {
    /// The path and body of its streamed request for `model`.
    fn request(self, model: &str) -> (String, Value) {
        let messages = json!([{"role": "user", "content": "hello"}]);
        let (path, mut body) = match self {
            Self::Chat => ("/v1/chat/completions", json!({"messages": messages})),
            Self::Responses => ("/v1/responses", json!({"input": "hello"})),
            Self::Claude => ("/v1/messages", json!({"messages": messages, "max_tokens": 100})),
            // The route names the model and the stream.
            Self::Gemini => {
                let path = format!("/v1beta/models/{model}:streamGenerateContent?alt=sse");
                return (
                    path,
                    json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]}),
                );
            }
        };
        body["model"] = model.into();
        body["stream"] = true.into();
        (path.to_owned(), body)
    }
}

/// One step of an upstream's streamed answer: its head, or bytes of its events.
#[derive(Clone)]
enum Part {
    Head,
    Data(String),
}

/// A Gemini response with `text`, and with usage that counts `output` candidate tokens.
fn gemini(text: Option<&str>, finished: bool, output: Option<u64>) -> Value {
    let mut body = json!({"modelVersion": "m", "responseId": "r1", "createTime": "2026-01-01T00:00:00Z"});
    if let Some(text) = text {
        body["candidates"] = json!([{"content": {"role": "model", "parts": [{"text": text}]}, "index": 0}]);
        if finished {
            body["candidates"][0]["finishReason"] = "STOP".into();
        }
    }
    if let Some(output) = output {
        body["usageMetadata"] =
            json!({"promptTokenCount": 3, "candidatesTokenCount": output, "totalTokenCount": 3 + output});
    }
    body
}

fn interaction(events: &[Value]) -> String {
    let event = |data: &Value| {
        let name = data["event_type"].as_str().unwrap();
        format!("event: {name}\ndata: {data}\n\n")
    };
    events.iter().map(event).collect()
}

impl Kind {
    /// The model a client asks for.
    fn model(self) -> &'static str {
        match self {
            Self::Interactions => "fast",
            Self::Antigravity => "gemini-3-flash",
            Self::AiStudio => "gemini-2.5-flash",
        }
    }

    /// The Gemini-shaped event this upstream sends for `body`; `trace` names its request.
    fn event(self, body: &Value, trace: &str) -> String {
        match self {
            Self::Antigravity => format!("data: {}\n\n", json!({"response": body, "traceId": trace})),
            _ => format!("data: {body}\n\n"),
        }
    }

    /// The head, an event without content, the first content `hi`, the last content, and the
    /// usage that completes the answer, in two halves.
    fn answer(self, trace: &str) -> [Part; 6] {
        let [preamble, first, last, usage] = match self {
            Self::Interactions => [
                interaction(&[json!({"event_type": "interaction.created",
                    "interaction": {"id": "int_1", "model": "up-model", "status": "in_progress"}})]),
                interaction(&[
                    json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
                    json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "hi"}}),
                ]),
                interaction(&[
                    json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": " there"}}),
                    json!({"event_type": "step.stop", "index": 0}),
                ]),
                interaction(&[json!({"event_type": "interaction.completed",
                    "interaction": {"id": "int_1", "model": "up-model", "status": "completed",
                        "usage": {"total_input_tokens": 3, "total_output_tokens": 4, "total_tokens": TOTAL}}})]),
            ],
            _ => [
                gemini(Some(""), false, None),
                gemini(Some("hi"), false, None),
                gemini(Some(" there"), true, None),
                gemini(None, false, Some(4)),
            ]
            .map(|body| self.event(&body, trace)),
        };
        let (half, rest) = usage.split_at(usage.len() / 2);
        [
            Part::Head,
            Part::Data(preamble),
            Part::Data(first),
            Part::Data(last),
            Part::Data(half.to_owned()),
            Part::Data(rest.to_owned()),
        ]
    }

    /// Content with the usage so far; Interactions reports usage only at its end.
    fn running(self, trace: &str) -> Option<Part> {
        match self {
            Self::Interactions => None,
            _ => Some(Part::Data(self.event(&gemini(Some(" and"), false, Some(1)), trace))),
        }
    }
}

/// The far end of the attempt's one upstream request.
enum Upstream {
    Http {
        /// The request, then each further connection, which gets no answer.
        asked: mpsc::UnboundedReceiver<()>,
        /// Bytes to send, the body in chunked framing.
        feed: mpsc::UnboundedSender<String>,
        /// The connection closed.
        closed: mpsc::UnboundedReceiver<()>,
    },
    Relay {
        browser: Box<wreq::ws::WebSocket>,
        /// The relayed request's ID.
        id: Value,
    },
}

/// An HTTP upstream on `listener` that answers its request with what the test feeds it.
fn http_upstream(listener: TcpListener) -> Upstream {
    let (asks, asked) = mpsc::unbounded_channel();
    let (feed, mut parts) = mpsc::unbounded_channel::<String>();
    let (closes, closed) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        asks.send(()).unwrap();
        let (mut read, mut write) = stream.split();
        let mut byte = [0; 1];
        let mut unanswered = Vec::new();
        loop {
            tokio::select! {
                _ = read.read(&mut byte) => break,
                Ok((other, _)) = listener.accept() => {
                    unanswered.push(other);
                    asks.send(()).unwrap();
                }
                // The gateway may have closed once the answer's last event arrived.
                bytes = parts.recv() => match bytes {
                    Some(bytes) => drop(write.write_all(bytes.as_bytes()).await),
                    None => break,
                },
            }
        }
        let _ = closes.send(());
    });
    Upstream::Http { asked, feed, closed }
}

async fn next_frame(browser: &mut wreq::ws::WebSocket, label: &str) -> Value {
    loop {
        let message = tokio::time::timeout(WAIT, browser.next()).await;
        let message = message.unwrap_or_else(|_| panic!("{label}: nothing for the browser"));
        if let Message::Text(text) = message.unwrap().unwrap() {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

async fn send_frame(browser: &mut wreq::ws::WebSocket, id: &Value, kind: &str, payload: Value) {
    let frame = json!({"id": id, "type": kind, "payload": payload});
    browser.send(Message::text(frame.to_string())).await.unwrap();
}

impl Upstream {
    async fn asked(&mut self, label: &str) {
        match self {
            Self::Http { asked, .. } => {
                let asked = tokio::time::timeout(WAIT, asked.recv()).await;
                asked.unwrap_or_else(|_| panic!("{label}: never asked")).unwrap();
            }
            Self::Relay { browser, id } => {
                let request = next_frame(browser, label).await;
                assert_eq!(request["type"], "http_request", "{label}");
                *id = request["id"].clone();
            }
        }
    }

    async fn send(&mut self, part: &Part) {
        match self {
            Self::Http { feed, .. } => {
                let bytes = match part {
                    Part::Head => "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                                   transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
                        .to_owned(),
                    Part::Data(data) => format!("{:x}\r\n{data}\r\n", data.len()),
                };
                feed.send(bytes).unwrap();
            }
            Self::Relay { browser, id } => {
                let (kind, payload) = match part {
                    Part::Head => (
                        "stream_start",
                        json!({"status": 200, "headers": {"Content-Type": ["text/event-stream"]}}),
                    ),
                    Part::Data(data) => ("stream_chunk", json!({"data": data})),
                };
                send_frame(browser, id, kind, payload).await;
            }
        }
    }

    /// Sends each part and lets the gateway read it before the next, so no two arrive as one.
    async fn release(&mut self, parts: &[Part]) {
        for part in parts {
            self.send(part).await;
            // The paused clock advances once every task waits.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Ends a whole answer, where its events do not.
    async fn end(&mut self) {
        match self {
            // Upstream may be gone already, where an event ended the answer.
            Self::Http { feed, .. } => drop(feed.send("0\r\n\r\n".to_owned())),
            Self::Relay { browser, id } => send_frame(browser, id, "stream_end", json!({})).await,
        }
    }

    /// The gateway gave the request up: it closed the connection, or the relay forgot it.
    async fn closed(&mut self, rt: &Runtime, label: &str) {
        match self {
            Self::Http { closed, .. } => {
                let closed = tokio::time::timeout(SECOND, closed.recv()).await;
                assert_eq!(closed.ok().flatten(), Some(()), "{label}: the upstream runs on");
            }
            // Nothing is sent for the request: a frame would wake the relay and end it by itself.
            Self::Relay { .. } => {
                let relay = &rt.executors.google.aistudio.relay;
                let forgotten = tokio::time::timeout(SECOND, async {
                    while relay.waiting() != 0 {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                });
                forgotten
                    .await
                    .unwrap_or_else(|_| panic!("{label}: the upstream runs on"));
                assert_eq!(relay.providers().len(), 1, "{label}: the browser stays");
            }
        }
    }
}

struct Gateway {
    _dir: tempfile::TempDir,
    counts: Arc<Counts>,
    writer: ck_quota::Writer,
    rt: Arc<Runtime>,
    addr: std::net::SocketAddr,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    /// The quota's revision before the request; each charge advances it by one.
    revision: u64,
}

/// A gateway whose only upstream is one of `kind`.
async fn start(kind: Kind) -> (Gateway, Upstream) {
    start_with(kind, false).await
}

/// [`start`]. `proxied`: the upstream is also the proxy of an Antigravity login.
async fn start_with(kind: Kind, proxied: bool) -> (Gateway, Upstream) {
    let http = match kind {
        Kind::AiStudio => None,
        _ => Some(TcpListener::bind("127.0.0.1:0").await.unwrap()),
    };
    let base = http
        .as_ref()
        .map(|listener| format!("http://{}", listener.local_addr().unwrap()))
        .unwrap_or_default();
    let (entries, provider) = match kind {
        Kind::Interactions => (
            format!(
                "api-keys:\n  interactions:\n    - {{name: up-a, base-url: '{base}', keys: [{{api-key: key-a}}], models: [{{name: up-model, alias: fast}}]}}\n"
            ),
            "up-a",
        ),
        Kind::Antigravity => (String::new(), "antigravity"),
        Kind::AiStudio => (
            "oauth:\n  providers:\n    aistudio:\n      relay-keys: [relay-key]\n".to_owned(),
            "aistudio",
        ),
    };
    let entries = format!("observability: {{usage: {{usage-statistics-enabled: true}}}}\n{entries}");
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, provider).await;
    rt.usage_queue().configure(true, &rt.config());
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = front.local_addr().unwrap();
    let app = crate::observability::api::router(&rt, crate::routes::router(rt.clone()));
    let server = tokio::spawn(axum::serve(front, app).into_future());
    let upstream = match http {
        Some(listener) => {
            if matches!(kind, Kind::Antigravity) {
                sign_in(&rt, &base, proxied);
            }
            http_upstream(listener)
        }
        None => connect_browser(&rt, addr).await,
    };
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    let revision = rt.control.quota().revisions().live;
    let gateway = Gateway {
        _dir: dir,
        counts,
        writer,
        rt,
        addr,
        server,
        revision,
    };
    (gateway, upstream)
}

/// Adds an Antigravity login that needs no preparation and calls `base`, `proxied` by it too.
fn sign_in(rt: &Runtime, base: &str, proxied: bool) {
    let mut login = json!({"type": "antigravity", "access_token": "fake-access", "project_id": "p",
        "expired": "2099-01-01T00:00:00Z", "base_url": base});
    if proxied {
        login["proxy_url"] = base.into();
    }
    let config = rt.config();
    let path = config.auth_dir.join("up.json");
    let login = login.to_string();
    let credential = ck_provider::credentials::from_file(&config.auth_dir, &path, login.as_bytes());
    assert!(rt.store().add_runtime(credential.unwrap().unwrap()));
}

async fn connect_browser(rt: &Runtime, addr: std::net::SocketAddr) -> Upstream {
    let response = wreq::Client::new()
        .websocket(format!("ws://{addr}/v1/ws"))
        .header("authorization", "Bearer relay-key")
        .send()
        .await
        .unwrap();
    let browser = response.into_websocket().await.unwrap();
    tokio::time::timeout(WAIT, async {
        while !rt.store().snapshot().iter().any(|c| c.provider == "aistudio") {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the browser is registered");
    Upstream::Relay {
        browser: Box::new(browser),
        id: Value::Null,
    }
}

impl Gateway {
    /// Posts `body` to `path` with `key`.
    async fn send(&self, key: &str, path: &str, body: &Value) -> TcpStream {
        let body = body.to_string();
        let head = head(&body).replacen("/v1/chat/completions", path, 1).replacen(
            "host: x\r\n",
            &format!("host: x\r\nauthorization: Bearer {key}\r\n"),
            1,
        );
        let mut client = TcpStream::connect(self.addr).await.unwrap();
        client.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
        client
    }
}

/// A request whose client has left.
struct Departed {
    gateway: Gateway,
    upstream: Upstream,
    left: Instant,
    /// Upstream had answered, so the attempt's lease has an outcome to report.
    answered: bool,
}

/// A client of `key` leaves once upstream sent `parts` of its answer and it has read `seen`. The
/// clock is paused from before it leaves.
async fn depart(kind: Kind, client: Client, key: &str, parts: &[Part], seen: Option<&str>, label: &str) -> Departed {
    let (gateway, mut upstream) = start(kind).await;
    let (path, body) = client.request(kind.model());
    let mut client = gateway.send(key, &path, &body).await;
    upstream.asked(label).await;
    for part in parts {
        upstream.send(part).await;
    }
    if let Some(text) = seen {
        read_until(&mut client, &format!("\"{text}\"")).await;
    }
    leave(gateway, upstream, client, !parts.is_empty()).await
}

/// `client` leaves, on a clock paused before.
async fn leave<C>(gateway: Gateway, upstream: Upstream, client: C, answered: bool) -> Departed {
    tokio::time::pause();
    // The paused clock advances once every task waits: the gateway has read what upstream sent.
    tokio::time::sleep(SECOND).await;
    let left = Instant::now();
    drop(client);
    Departed {
        gateway,
        upstream,
        left,
        answered,
    }
}

impl Departed {
    /// Waits for the attempt to end and upstream to lose its request. How long the attempt ran on
    /// without its client.
    async fn settled(&mut self, label: &str) -> Duration {
        let rt = self.gateway.rt.clone();
        tokio::time::timeout(90 * SECOND, async {
            while rt.control.request_ids().live() != 0 || self.answered && outcomes().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{label}: the attempt never ended"));
        let open = self.left.elapsed();
        tokio::time::resume();
        self.upstream.closed(&rt, label).await;
        assert_eq!(outcomes().len(), usize::from(self.answered), "{label}");
        assert_eq!(rt.store.stats().failure, 0, "{label}");
        open
    }

    /// Checks that `charged` tokens were debited once.
    async fn debited(self, label: &str, charged: u64) {
        self.gateway.server.abort();
        let charges = self.gateway.rt.control.quota().revisions().live - self.gateway.revision;
        self.gateway.writer.shutdown().await.unwrap();
        assert_eq!(self.gateway.counts.used("key-2"), charged, "{label}");
        assert_eq!(charges, u64::from(charged > 0), "{label}: charged once");
    }

    /// [`Self::settled`] and [`Self::debited`] for an HTTP request, whose client's leaving is
    /// recorded with `reported` tokens.
    async fn ended(mut self, label: &str, reported: u64, charged: u64) -> Duration {
        let open = self.settled(label).await;
        let records = self.gateway.rt.usage_queue().pop_oldest(10);
        assert_eq!(records.len(), 1, "{label}");
        let record: Value = serde_json::from_slice(&records[0]).unwrap();
        assert_client_left(label, &record, &outcomes(), reported);
        self.debited(label, charged).await;
        open
    }
}

fn outcomes() -> Vec<Selected> {
    OWNER_RESULTS.with_borrow(|probe| {
        let results = probe.as_ref().unwrap();
        results.iter().map(|(_, outcome)| outcome.clone()).collect()
    })
}

/// Upstream completes its answer five seconds after the client left, wherever in the answer that
/// was: it is read until then and the whole usage is charged.
async fn completes(kind: Kind) {
    for (stage, sent, seen) in [
        ("before its head", 0, None),
        ("before the first content", 2, None),
        ("in the middle", 3, Some("hi")),
        ("before its usage", 4, Some(" there")),
        ("within its usage", 5, Some(" there")),
    ] {
        let label = format!("{kind:?}, {stage}");
        let parts = kind.answer(&uuid::Uuid::new_v4().to_string());
        let mut departed = depart(kind, Client::Chat, METERED, &parts[..sent], seen, &label).await;
        tokio::time::sleep(5 * SECOND).await;
        assert_eq!(
            departed.gateway.rt.control.request_ids().live(),
            1,
            "{label}: not read on"
        );
        departed.upstream.release(&parts[sent..]).await;
        departed.upstream.end().await;
        let open = departed.ended(&label, TOTAL, TOTAL).await;
        assert!((5 * SECOND..6 * SECOND).contains(&open), "{label}: {open:?}");
    }
}

#[tokio::test]
async fn a_departed_metered_client_is_charged_a_completed_interactions_answer() {
    completes(Kind::Interactions).await;
}

#[tokio::test]
async fn a_departed_metered_client_is_charged_a_completed_antigravity_answer() {
    completes(Kind::Antigravity).await;
}

#[tokio::test]
async fn a_departed_metered_client_is_charged_a_completed_ai_studio_answer() {
    completes(Kind::AiStudio).await;
}

/// Without a quota there is no usage to wait for: the upstream request ends with its client.
#[tokio::test]
async fn a_departed_client_without_a_quota_ends_its_upstream_request() {
    for kind in KINDS {
        let label = format!("{kind:?}, no quota");
        let parts = kind.answer(&uuid::Uuid::new_v4().to_string());
        let departed = depart(kind, Client::Chat, PLAIN, &parts[..3], Some("hi"), &label).await;
        let open = departed.ended(&label, 0, 0).await;
        assert!(open < SECOND, "{label}: {open:?}");
    }
}
