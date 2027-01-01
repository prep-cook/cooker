//! A Responses WebSocket turn on xAI's upstream socket (`session::Turns`) against a loopback
//! xAI: the one `response.create` each turn sends, the upstream frames reaching the ingress
//! as received, socket loss as the attempt's failure with no second send, cancel, warmup and
//! `compaction_trigger`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::response::{IntoResponse, Response};
use ck_provider::exec::{CaptureEvent, CaptureObserver, CaptureSink, UsageSink};
use ck_provider::exec_session::{CancelTurn, Turns};
use ck_provider::pipeline;
use ck_provider::xai::XaiExecutor;
use futures_util::StreamExt;
use tokio::sync::watch;

use super::*;

#[path = "socket/turn_lifecycle.rs"]
mod turn_lifecycle;

const SESSION: &str = "conn-1";

/// What the loopback does after one received text frame.
#[derive(Clone, Default)]
struct Act {
    send: Vec<String>,
    end: End,
}

#[derive(Clone, Copy, Default, Debug)]
enum End {
    /// Keeps the socket for the next frame.
    #[default]
    Open,
    /// Sends a close frame with this code.
    Close(u16),
    /// Ends the connection without a close frame.
    Drop,
    /// Sends a binary message.
    Binary,
}

impl Act {
    fn send(frames: Vec<String>) -> Self {
        Self {
            send: frames,
            end: End::Open,
        }
    }

    fn then(mut self, end: End) -> Self {
        self.end = end;
        self
    }
}

#[derive(Default)]
struct Script {
    /// One act per received text frame, across connections.
    acts: VecDeque<Act>,
    frames: Vec<Value>,
    upgrades: Vec<http::HeaderMap>,
    plain_requests: usize,
}

#[derive(Clone)]
struct Shared {
    script: Arc<Mutex<Script>>,
    /// Connections that ended, counted.
    ended: watch::Sender<usize>,
}

/// A loopback xAI answering upgrades on any path.
struct XaiSocket {
    shared: Shared,
    addr: String,
    task: tokio::task::JoinHandle<()>,
}

impl XaiSocket {
    async fn start(acts: impl IntoIterator<Item = Act>) -> Self {
        let shared = Shared {
            script: Arc::new(Mutex::new(Script {
                acts: acts.into_iter().collect(),
                ..Script::default()
            })),
            ended: watch::channel(0).0,
        };
        let app = axum::Router::new().fallback(upgrade).with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { shared, addr, task }
    }

    fn credential(&self) -> Credential {
        let mut credential = crate::support::credential("xai", &format!("http://{}/v1", self.addr), TOKEN);
        credential.attributes.insert("websockets".into(), "true".into());
        credential
    }

    fn frames(&self) -> Vec<Value> {
        self.shared.script.lock().unwrap().frames.clone()
    }

    fn dials(&self) -> usize {
        self.shared.script.lock().unwrap().upgrades.len()
    }

    /// Waits until `count` connections ended on the upstream side.
    async fn ended(&self, count: usize) {
        let mut ended = self.shared.ended.subscribe();
        tokio::time::timeout(Duration::from_secs(5), ended.wait_for(|n| *n >= count))
            .await
            .expect("the upstream connection ends")
            .unwrap();
    }
}

impl Drop for XaiSocket {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn upgrade(State(shared): State<Shared>, request: axum::extract::Request) -> Response {
    let (mut parts, _) = request.into_parts();
    if !parts.headers.contains_key("upgrade") {
        shared.script.lock().unwrap().plain_requests += 1;
        return http::StatusCode::NOT_FOUND.into_response();
    }
    shared.script.lock().unwrap().upgrades.push(parts.headers.clone());
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &()).await.unwrap();
    upgrade.on_upgrade(move |socket| async move {
        serve(socket, &shared).await;
        shared.ended.send_modify(|n| *n += 1);
    })
}

async fn serve(mut socket: WebSocket, shared: &Shared) {
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else { continue };
        let act = {
            let mut script = shared.script.lock().unwrap();
            script.frames.push(serde_json::from_str(text.as_str()).unwrap());
            script.acts.pop_front().unwrap_or_default()
        };
        for frame in act.send {
            if socket.send(Message::text(frame)).await.is_err() {
                return;
            }
        }
        match act.end {
            End::Open => {}
            End::Drop => return,
            End::Binary => {
                let _ = socket.send(Message::Binary(vec![1u8, 2, 3].into())).await;
            }
            End::Close(code) => {
                let close = CloseFrame {
                    code,
                    reason: "connection lifetime reached".into(),
                };
                let _ = socket.send(Message::Close(Some(close))).await;
                // The client's answer, or its end.
                let _ = socket.recv().await;
                return;
            }
        }
    }
}

/// Grok's frames for one answer "hello" with response id `id`, completion included.
fn answer(id: &str) -> Vec<String> {
    sse()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| data.replace(r#""id":"resp_1""#, &format!(r#""id":"{id}""#)))
        .collect()
}

/// Grok's frames up to its `response.created`.
fn created() -> Vec<String> {
    answer("resp_1").into_iter().take(1).collect()
}

/// One turn's request stream and the attempt's response stream, until a turn takes it.
struct Fenced {
    writer: Writer,
    response: Option<Writer>,
}

/// Fences `body`, then runs `with` on the attempt, the request handle and the streams.
async fn fenced<T>(
    streams: &Streams,
    exchange: &Exchange,
    executor: &XaiExecutor,
    (body, session): (&str, Option<&str>),
    with: impl AsyncFnOnce(&ck_provider::types::Attempt<'_>, &mut ck_provider::types::Request<'_>, &mut Fenced) -> T,
) -> (T, Writer) {
    let mut writer = streams.request();
    let response = streams.response(&writer);
    let mut ingress = responses::request::Ingress::new(
        &mut writer,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        LIMIT,
    )
    .unwrap();
    for chunk in body.as_bytes().chunks(64) {
        ingress.advance(&mut writer, chunk).unwrap();
    }
    let attempt = exchange.attempt();
    let validated = ingress
        .finish(&mut writer, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| pipeline::refence(executor, &attempt, fenced.view()))
        .expect("the fence accepts");
    let validated = pipeline::refence(executor, &attempt, validated.view()).expect("the re-fence accepts");
    let mut request = exchange.request(validated);
    request.client.execution_session = session;
    let mut fenced = Fenced {
        writer,
        response: Some(response),
    };
    let out = with(&attempt, &mut request, &mut fenced).await;
    (out, fenced.writer)
}

type Turned = Result<(Started, Option<<XaiExecutor as Turns>::Cancel>), ExecError>;

/// Starts one turn of `body` through the pipeline on the client connection's session.
async fn start(streams: &Streams, exchange: &Exchange, executor: &XaiExecutor, body: &str) -> (Turned, Writer) {
    start_in(streams, exchange, executor, body, Some(SESSION)).await
}

/// [`start`] with the execution session `session`.
async fn start_in(
    streams: &Streams,
    exchange: &Exchange,
    executor: &XaiExecutor,
    body: &str,
    session: Option<&str>,
) -> (Turned, Writer) {
    fenced(
        streams,
        exchange,
        executor,
        (body, session),
        async |attempt, request, f| {
            let response = f.response.take().unwrap();
            let readers = streams.readers(response.id());
            pipeline::start_turn(executor, attempt, request, &mut f.writer, response, readers).await
        },
    )
    .await
}

/// One turn of `body` to its end: the producer's outcome and the response stream.
async fn turn(
    streams: &Streams,
    exchange: &Exchange,
    executor: &XaiExecutor,
    body: &str,
) -> (Result<(), ExecError>, Published, Writer) {
    let (started, _request) = start(streams, exchange, executor, body).await;
    let (started, _cancel) = started.expect("the turn starts");
    tokio::time::timeout(Duration::from_secs(5), produce(streams, started))
        .await
        .expect("the turn ends")
}

fn request(input: Value) -> String {
    json!({"model": MODEL, "input": input}).to_string()
}

fn user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

#[tokio::test]
async fn a_turn_charges_the_sent_image_tool() {
    let mut frames = answer("resp_1");
    let last = frames.last_mut().unwrap();
    let mut end: Value = serde_json::from_str(last).unwrap();
    end["response"]["tool_usage"] = json!({"image_gen":{"output_tokens":3,"total_tokens":3}});
    *last = end.to_string();
    let upstream = XaiSocket::start([Act::send(frames)]).await;
    let streams = Streams::new();
    let exchange = Exchange::new(upstream.credential(), "grok-4.6", "/v1/responses");
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let body = json!({"model":"grok-4.6","input":"hi","tools":[{"type":"image_generation","model":"gpt-image-2"}]});
    let (outcome, _, stream) = turn(&streams, &exchange, &executor, &body.to_string()).await;
    outcome.unwrap();
    assert_eq!(upstream.frames()[0]["tools"][0]["model"], "gpt-image-2");
    let (usage, _) = ck_provider::usage_snapshot::read(stream.allocator(), streams.reader(stream.id())).await;
    assert_eq!(usage.scoped().next().unwrap().0, "tool:gpt-image-2");
}

/// One turn sends one `response.create` carrying the request as fenced, and the body hands
/// every upstream frame to the ingress unchanged, one SSE event each. The capture records
/// the frame sent, the handshake and every frame received.
#[tokio::test]
async fn a_turn_sends_one_create_and_passes_frames_unchanged() {
    let upstream = XaiSocket::start([Act::send(answer("resp_1"))]).await;
    let streams = Streams::new();
    let (captured, usage) = Captured::sink();
    let mut exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
    exchange.usage = usage;
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let body = request(json!([user("hi")]));
    let want: Vec<String> = answer("resp_1").iter().map(|f| format!("data: {f}\n\n")).collect();
    // The producer stops reading at the completion; the body itself waits for more.
    let session = (body.as_str(), Some(SESSION));
    let (got, _request) = fenced(&streams, &exchange, &executor, session, async |attempt, request, f| {
        let streams = ck_provider::types::Streams {
            request: &mut f.writer,
            published: streams.reader(f.response.as_ref().unwrap().id()),
            response: f.response.as_mut().unwrap(),
        };
        let turn = executor.turn(attempt, request, streams).await.expect("the turn starts");
        let chunks = turn.upstream.body.take(want.len()).collect::<Vec<_>>();
        tokio::time::timeout(Duration::from_secs(5), chunks)
            .await
            .expect("every frame arrives")
            .into_iter()
            .map(|chunk| String::from_utf8_lossy(&chunk.expect("a frame")).into_owned())
            .collect::<Vec<_>>()
    })
    .await;
    assert_eq!(got, want);

    let frames = upstream.frames();
    assert_eq!(frames.len(), 1);
    let sent = &frames[0];
    assert_eq!(sent["type"], "response.create", "{sent}");
    assert_eq!(sent["model"], MODEL, "{sent}");
    assert_eq!(sent["input"], json!([user("hi")]), "{sent}");
    for absent in ["stream", "stream_options", "background", "previous_response_id"] {
        assert!(sent.get(absent).is_none(), "{absent}: {sent}");
    }
    assert_eq!(sent["store"], false, "nothing is stored at xAI, as over HTTP: {sent}");
    let upgrade = &upstream.shared.script.lock().unwrap().upgrades[0];
    assert_eq!(upgrade["authorization"], format!("Bearer {TOKEN}"));
    assert_eq!(upgrade["user-agent"], "cooker", "Q13: API keys identify as cooker");
    let mut want = vec!["request WEBSOCKET".to_owned(), "handshake 101".to_owned()];
    want.extend(answer("resp_1").iter().map(|f| format!("response {f}")));
    assert_eq!(captured.lines(), want);
}

/// Turns on one socket keep no history between them: each sends its own request's expanded
/// input, a client `previous_response_id` never reaches xAI, and xAI's response ids reach
/// the canonical stream as xAI sent them, a repeated id included.
#[tokio::test]
async fn turns_send_their_own_history_and_keep_xai_ids() {
    let upstream = XaiSocket::start([Act::send(answer("resp_1")), Act::send(answer("resp_1"))]).await;
    let streams = Streams::new();
    let exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let expanded = json!([user("first"), message("hello"), user("second")]);
    let bodies = [
        request(json!([user("first")])),
        json!({"model": MODEL, "previous_response_id": "resp_1", "input": expanded}).to_string(),
    ];
    for body in &bodies {
        let (outcome, published, _) = turn(&streams, &exchange, &executor, body).await;
        outcome.unwrap();
        assert_eq!(published.terminal, Some(Terminal::Done));
        let records = records(&published).concat();
        assert!(
            records.contains("resp_1") && !records.contains("resp_1-xai"),
            "{records}"
        );
    }
    let frames = upstream.frames();
    assert_eq!(upstream.dials(), 1, "both turns share the socket");
    assert_eq!(frames[0]["input"], json!([user("first")]));
    assert_eq!(frames[1]["input"].as_array().unwrap().len(), 3, "{}", frames[1]);
    assert_eq!(frames[1]["input"][2], user("second"));
    assert!(frames[1].get("previous_response_id").is_none(), "{}", frames[1]);
}

/// How a turn ends.
#[derive(Debug)]
enum Want {
    /// The response completes, with a usage record when it carries usage.
    Done { usage: bool },
    /// The attempt fails with this status and scope, and the stream's error record carries
    /// `record` as its status.
    Failed { outcome: (u16, FailureScope), record: u16 },
}

/// The status of the stream's `error` record.
fn error_status(published: &Published) -> Option<u64> {
    let record = errors(published).pop()?;
    let data = record.split_once("data: ")?.1.trim_end();
    serde_json::from_str::<Value>(data).ok()?["status"].as_u64()
}

/// How a turn ends for each upstream ending. xAI's WebSocket `response.done` ends a turn
/// like a completion, and `response.incomplete` ends it with or without the apply_patch
/// bridge. A turn that completes records its usage once and leaves the socket for the next
/// turn. A lost socket (xAI's 59-minute connection end among them) is a
/// transport failure that may fail over before the client commit, and the request is never
/// sent a second time; an apply_patch call it cuts off is the bridge's 502 for the client.
#[tokio::test]
async fn upstream_endings_are_attempt_failures_without_a_second_send() {
    let after_created = |frame: &str| Act::send(created().into_iter().chain([frame.to_owned()]).collect());
    let usage = r#""usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}"#;
    let done = format!(
        r#"{{"type":"response.done","response":{{"id":"resp_d","status":"completed","model":"grok-4.3","output":[],{usage}}}}}"#
    );
    let incomplete = format!(
        r#"{{"type":"response.incomplete","response":{{"id":"resp_1","status":"incomplete","model":"grok-4.3","incomplete_details":{{"reason":"max_output_tokens"}},"output":[],{usage}}}}}"#
    );
    let patch_call = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"a","call_id":"call_a","name":"apply_patch","arguments":""}}"#;
    let plain = request(json!([user("hi")]));
    let patching =
        json!({"model": MODEL, "input": [user("patch")], "tools": [{"type": "custom", "name": "apply_patch"}]})
            .to_string();
    let failed = |status, scope| Want::Failed {
        outcome: (status, scope),
        record: status,
    };
    let cases = [
        (
            "completed",
            &plain,
            Act::send(answer("resp_1")),
            Want::Done { usage: true },
        ),
        (
            "done as the only terminal",
            &plain,
            Act::send(vec![done]),
            Want::Done { usage: true },
        ),
        (
            "incomplete",
            &plain,
            after_created(&incomplete),
            Want::Done { usage: true },
        ),
        (
            "incomplete with the apply_patch bridge",
            &patching,
            after_created(&incomplete),
            Want::Done { usage: true },
        ),
        (
            "close mid-turn",
            &plain,
            Act::send(created()).then(End::Close(1001)),
            failed(500, FailureScope::Transport),
        ),
        (
            "drop mid-turn",
            &plain,
            Act::send(created()).then(End::Drop),
            failed(500, FailureScope::Transport),
        ),
        (
            "drop during an apply_patch call",
            &patching,
            after_created(patch_call).then(End::Drop),
            Want::Failed {
                outcome: (500, FailureScope::Transport),
                record: 502,
            },
        ),
        (
            "binary message",
            &plain,
            Act::send(created()).then(End::Binary),
            failed(500, FailureScope::Transport),
        ),
        (
            "close 1009",
            &plain,
            Act::send(created()).then(End::Close(1009)),
            failed(413, FailureScope::Request),
        ),
        (
            "error frame",
            &plain,
            after_created(
                r#"{"type":"error","status":400,"error":{"code":"previous_response_not_found","message":"Previous response not found","param":"previous_response_id"}}"#,
            ),
            failed(400, FailureScope::Request),
        ),
        (
            "bare error",
            &plain,
            after_created(r#"{"error":{"code":"429","message":"slow down"}}"#),
            failed(429, FailureScope::Model),
        ),
    ];
    for (name, body, act, want) in cases {
        let upstream = XaiSocket::start([act, Act::send(answer("resp_2"))]).await;
        let streams = Streams::new();
        let exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
        let executor = XaiExecutor::with_client(wreq::Client::new());
        let (outcome, published, _) = turn(&streams, &exchange, &executor, body).await;
        let usage_records = records(&published)
            .iter()
            .filter(|r| r.contains("event: x_ck.usage"))
            .count();
        match want {
            Want::Done { usage } => {
                outcome.unwrap_or_else(|e| panic!("{name}: {e:?}"));
                assert_eq!(published.terminal, Some(Terminal::Done), "{name}");
                assert_eq!(usage_records, usize::from(usage), "{name}: {:?}", records(&published));
                let (next, published, _) = turn(&streams, &exchange, &executor, &plain).await;
                next.unwrap_or_else(|e| panic!("{name}, next turn: {e:?}"));
                assert_eq!(published.terminal, Some(Terminal::Done), "{name}, next turn");
                assert_eq!((upstream.dials(), upstream.frames().len()), (1, 2), "{name}");
                continue;
            }
            Want::Failed { outcome: want, record } => {
                let error = outcome.expect_err(name);
                assert_eq!((error.status, error.scope), want, "{name}: {error:?}");
                assert_eq!(published.terminal, Some(Terminal::UpstreamError), "{name}");
                assert_eq!(error_status(&published), Some(u64::from(record)), "{name}");
            }
        }
        assert_eq!((upstream.dials(), upstream.frames().len()), (1, 1), "{name}");
    }
}

/// The socket's capture events, in order.
#[derive(Default)]
struct Captured(Mutex<Vec<String>>);

impl CaptureObserver for Captured {
    fn record(&self, event: CaptureEvent<'_>) {
        let line = match event {
            CaptureEvent::WebsocketRequest(request) => format!("request {}", request.method),
            CaptureEvent::WebsocketHandshake(status, _) => format!("handshake {status}"),
            CaptureEvent::WebsocketResponse(payload) => {
                format!("response {}", String::from_utf8_lossy(payload))
            }
            CaptureEvent::WebsocketError { stage, error } => format!("error {stage}: {error}"),
            _ => return,
        };
        self.0.lock().unwrap().push(line);
    }
}

impl Captured {
    fn sink() -> (Arc<Self>, UsageSink) {
        let captured = Arc::new(Self::default());
        (
            captured.clone(),
            UsageSink::default().with_capture(CaptureSink::new(captured)),
        )
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn grok_multi_search_reaches_a_responses_socket() {
    let body = multi_search::FIXTURE;
    let frames = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(str::to_owned)
        .collect();
    let upstream = XaiSocket::start([Act::send(frames)]).await;
    let exchange = Exchange::new(upstream.credential(), "grok-4.7", "/v1/responses");
    let streams = Streams::new();
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let (result, published, mut owner) = turn(&streams, &exchange, &executor, multi_search::REQUEST).await;
    result.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    multi_search::assert_responses(&streams, &mut owner, body, BodyMode::Streaming);
}
