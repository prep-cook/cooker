//! Responses WebSocket framing over the same Flow as HTTP Responses.

mod interrupt;
mod requests;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::{Bytes, to_bytes};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, MatchedPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ck_data_control::continuation::SocketKey;
use ck_provider::exec::Caller;
use ck_provider::executors::TurnCancel;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, mpsc};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use super::{Input, Protocol, SocketTurn, handle_input};
use crate::runtime::state::Runtime;
use interrupt::{Reply, Running};
use requests::{APPEND, CREATE, delete, error_payload, sanitize_error_text, set_raw};

const TURN_STATE: &str = "x-codex-turn-state";
const MAX_MESSAGE: usize = crate::MAX_REQUEST_BYTES;
const WAITING: usize = 1;
/// Enough of an unknown `type` to recognise it. Echoed whole, a large one would be escaped and
/// copied into the answer at several times the size of its message.
const MAX_ECHOED_TYPE: usize = 64;
const CLOSE_WITHIN: Duration = Duration::from_secs(1);
/// How long a turn, or an HTTP request of a key with a quota, may run on upstream after its client
/// disconnected, to report its usage.
pub(super) const DRAIN_WITHIN: Duration = Duration::from_secs(30);

pub(crate) async fn upgrade(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    matched: MatchedPath,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(ws) = ws else {
        return upgrade_rejected();
    };
    let path = match matched.as_str() {
        "/backend-api/codex/responses" => "/backend-api/codex/responses",
        _ => "/v1/responses",
    };
    let turn_state = headers
        .get(TURN_STATE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| HeaderValue::from_str(v).ok());
    // Track the upgrade before Hyper detaches its IO from the HTTP connection.
    let tracked = rt.tasks.token();
    let execution = Arc::new(ExecutionSession {
        id: uuid::Uuid::new_v4().simple().to_string(),
        runtime: Arc::downgrade(&rt),
    });
    let connection = Connection {
        rt,
        caller,
        headers,
        path,
        peer: peer.map(|Extension(peer)| peer.0),
        pin: Arc::default(),
        execution,
        running: Running::default(),
        origin: crate::observability::api::current_clock(),
    };
    let mut response =
        ws.max_message_size(MAX_MESSAGE)
            .max_frame_size(MAX_MESSAGE)
            .on_upgrade(move |socket| async move {
                let _tracked = tracked;
                connection.run(socket).await;
            });
    if let Some(turn_state) = turn_state {
        response.headers_mut().insert(TURN_STATE, turn_state);
    }
    response
}

pub(crate) fn upgrade_rejected() -> Response {
    let mut response = (StatusCode::BAD_REQUEST, "Bad Request\n").into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
    response
}

/// Connection identity for provider sockets, separate from routing and history scope.
pub(super) struct ExecutionSession {
    pub(super) id: String,
    runtime: Weak<Runtime>,
}

impl Drop for ExecutionSession {
    fn drop(&mut self) {
        // The active finalizer also holds this guard, so it can send a transport cancel before cleanup.
        if let Some(rt) = self.runtime.upgrade() {
            rt.executors.close_session(&self.id);
        }
    }
}

/// Waits for the producer of a turn or request whose client disconnected to read the terminal
/// event; a turn with a `transport` is cancelled there first. `None` when `until` passes or
/// `shutdown` comes first.
pub(super) async fn drain<T>(
    shutdown: &CancellationToken,
    transport: Option<&TurnCancel>,
    until: tokio::time::Instant,
    producer: &mut JoinHandle<T>,
) -> Option<Result<T, JoinError>> {
    let ended = async {
        if let Some(transport) = transport {
            transport.cancel().await;
        }
        producer.await
    };
    tokio::select! {
        // The cancel command is written before a shutdown ends the wait.
        biased;
        ended = tokio::time::timeout_at(until, ended) => ended.ok(),
        () = shutdown.cancelled() => None,
    }
}

struct Connection {
    rt: Arc<Runtime>,
    caller: Caller,
    headers: HeaderMap,
    path: &'static str,
    peer: Option<SocketAddr>,
    pin: Arc<SocketKey>,
    execution: Arc<ExecutionSession>,
    running: Running,
    /// The upgrade request's arrival, for each turn's usage record.
    origin: Arc<crate::observability::api::Clock>,
}

#[derive(Clone)]
struct Sink {
    writer: Arc<Mutex<SplitSink<WebSocket, Message>>>,
    counts: Arc<Counts>,
}

#[derive(Default)]
struct Counts {
    messages_in: AtomicU64,
    bytes_in: AtomicU64,
    messages_out: AtomicU64,
    bytes_out: AtomicU64,
}

impl Sink {
    async fn text(&self, payload: String) -> bool {
        self.counts.messages_out.fetch_add(1, Ordering::Relaxed);
        self.counts.bytes_out.fetch_add(payload.len() as u64, Ordering::Relaxed);
        self.writer
            .lock()
            .await
            .send(Message::Text(payload.into()))
            .await
            .is_ok()
    }

    async fn close(&self, code: u16) {
        let close = Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        }));
        let _ = tokio::time::timeout(CLOSE_WITHIN, async { self.writer.lock().await.send(close).await }).await;
    }
}

#[derive(Clone, Copy)]
enum End {
    ClientClose(Option<u16>),
    ClientGone,
    RelayError,
    Shutdown,
}

impl End {
    fn labels(self) -> (&'static str, &'static str, Option<u16>) {
        match self {
            Self::ClientClose(code) => ("client_close", "client", code),
            Self::ClientGone => ("client_gone", "client", None),
            Self::RelayError => ("relay_error", "gateway", Some(1011)),
            Self::Shutdown => ("shutdown", "gateway", Some(1001)),
        }
    }
}

impl Connection {
    async fn run(self, websocket: WebSocket) {
        let started = Instant::now();
        let (writer, stream) = websocket.split();
        let sink = Sink {
            writer: Arc::new(Mutex::new(writer)),
            counts: Arc::default(),
        };
        let (turns, mut waiting) = mpsc::channel(WAITING);
        let reader = read_input(stream, turns, sink.clone(), &self);
        tokio::pin!(reader);
        let shutdown = self.rt.response_shutdown.cancelled();
        tokio::pin!(shutdown);
        let (end, cancelled) = loop {
            let frame = tokio::select! {
                biased;
                () = &mut shutdown => break (End::Shutdown, false),
                end = &mut reader => break (end, false),
                frame = waiting.recv() => frame,
            };
            let Some(frame) = frame else {
                break (End::ClientGone, false);
            };
            let cancel = self.rt.response_shutdown.child_token();
            let turn = self.turn(&sink, frame, cancel.clone());
            tokio::pin!(turn);
            let ended = tokio::select! {
                biased;
                () = &mut shutdown => Some(End::Shutdown),
                end = &mut reader => Some(end),
                ended = &mut turn => ended,
            };
            if let Some(end) = ended {
                cancel.cancel();
                break (end, true);
            }
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            crate::net::heap_trim::activity();
        };
        self.rt.responses.unpin(&self.pin);
        if matches!(end, End::RelayError | End::Shutdown)
            && let Some(code) = end.labels().2
        {
            sink.close(code).await;
        }
        log_end(end, started, &sink.counts, cancelled);
    }

    async fn turn(&self, sink: &Sink, frame: Bytes, cancel: CancellationToken) -> Option<End> {
        let payload = String::from_utf8_lossy(&frame);
        let body = Bytes::from(set_raw(&delete(&payload, "type"), "stream", "true"));
        let turn = SocketTurn {
            pin: self.pin.clone(),
            execution: self.execution.clone(),
            cancel: cancel.clone(),
            path: self.path,
            peer: self.peer,
        };
        let turn = handle_input(
            Protocol::Responses { codex: false },
            None,
            self.rt.clone(),
            self.caller.clone(),
            self.headers.clone(),
            Input::Socket { body, turn },
        );
        let response = self.origin.turn(turn).await;
        let status = response.status();
        if !status.is_success() {
            // The event stands for the refusal's status line, so it carries the wait, and no
            // other header.
            let retry: HeaderMap = (response.headers().get(header::RETRY_AFTER))
                .map(|wait| (header::RETRY_AFTER, wait.clone()))
                .into_iter()
                .collect();
            let body = to_bytes(response.into_body(), MAX_MESSAGE).await.unwrap_or_default();
            let text = sanitize_error_text(status.as_u16(), &String::from_utf8_lossy(&body));
            return (!sink.text(error_payload(status.as_u16(), &text, Some(&retry))).await).then_some(End::ClientGone);
        }
        let mut body = response.into_body().into_data_stream();
        let mut events = Events::default();
        let mut reply = Reply::new(&self.running);
        loop {
            let chunk = tokio::select! {
                biased;
                () = reply.interrupted() => {
                    // The turn ends like one whose client left, and is read on for its usage.
                    cancel.cancel();
                    return (!sink.text(reply.ending()).await).then_some(End::ClientGone);
                }
                chunk = body.next() => chunk,
            };
            let Ok(chunk) = chunk? else {
                return Some(End::RelayError);
            };
            for payload in events.push(&chunk) {
                reply.follow(&payload);
                if !sink.text(payload).await {
                    return Some(End::ClientGone);
                }
            }
        }
    }

    /// Interrupts the running turn if `frame` names its response. The turn gives up its place in
    /// the history first, so it never replaces the one before it; a published turn has ended.
    fn interrupt(&self, frame: &[u8]) -> bool {
        self.running.interrupt(frame, |id| self.rt.responses.release(id))
    }
}

async fn read_input(
    mut stream: SplitStream<WebSocket>,
    turns: mpsc::Sender<Bytes>,
    sink: Sink,
    connection: &Connection,
) -> End {
    use ck_provider::json;

    loop {
        let frame = match stream.next().await {
            Some(Ok(Message::Text(text))) => Bytes::from(text),
            Some(Ok(Message::Binary(bytes))) => bytes,
            Some(Ok(Message::Close(frame))) => return End::ClientClose(frame.map(|frame| frame.code)),
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return End::ClientGone,
        };
        sink.counts.messages_in.fetch_add(1, Ordering::Relaxed);
        sink.counts.bytes_in.fetch_add(frame.len() as u64, Ordering::Relaxed);
        let kind = json::get(&frame, "type");
        let refusal = match &*kind.bytes() {
            _ if kind.kind != json::Kind::String => Some(error_payload(
                400,
                "websocket request requires a string field: type",
                None,
            )),
            b"response.interrupt" => (!connection.interrupt(&frame)).then(|| {
                error_payload(
                    400,
                    "no response in flight on an upstream websocket for response.interrupt",
                    None,
                )
            }),
            kind if kind == CREATE.as_bytes() || kind == APPEND.as_bytes() => match turns.try_send(frame) {
                Ok(()) => None,
                Err(mpsc::error::TrySendError::Full(_)) => Some(overloaded()),
                Err(mpsc::error::TrySendError::Closed(_)) => return End::ClientGone,
            },
            kind => Some(unsupported_type(kind)),
        };
        if let Some(refusal) = refusal
            && !sink.text(refusal).await
        {
            return End::ClientGone;
        }
    }
}

fn unsupported_type(kind: &[u8]) -> String {
    let kind = String::from_utf8_lossy(&kind[..kind.len().min(MAX_ECHOED_TYPE)]);
    error_payload(400, &format!("unsupported websocket request type: {kind}"), None)
}

fn log_end(end: End, started: Instant, counts: &Counts, cancelled: bool) {
    let (cause, initiator, close_code) = end.labels();
    let count = |c: &AtomicU64| c.load(Ordering::Relaxed);
    macro_rules! record {
        ($level:ident) => {
            tracing::$level!(
                target: "ck_server::responses_ws",
                event = "responses_ws_end", cause, initiator, close_code,
                duration_ms = started.elapsed().as_millis() as u64,
                messages_in = count(&counts.messages_in), bytes_in = count(&counts.bytes_in),
                messages_out = count(&counts.messages_out), bytes_out = count(&counts.bytes_out),
                upstream_cancelled = cancelled, "responses_ws_end"
            )
        };
    }
    match end {
        End::ClientClose(_) | End::Shutdown => record!(info),
        End::ClientGone => record!(warn),
        End::RelayError => record!(error),
    }
}

/// The SSE events of a committed turn's body, as the `data` payloads a text frame carries.
#[derive(Default)]
struct Events {
    pending: Vec<u8>,
}

impl Events {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(end) = self.pending.windows(2).position(|w| w == b"\n\n") {
            let event: Vec<u8> = self.pending.drain(..end + 2).collect();
            let data: Vec<&[u8]> = event
                .split(|b| *b == b'\n')
                .filter_map(|line| line.strip_prefix(b"data:"))
                .map(|data| data.strip_prefix(b" ").unwrap_or(data))
                .collect();
            if data.is_empty() || data == [b"[DONE]"] {
                continue;
            }
            out.push(String::from_utf8_lossy(&data.join(&b'\n')).into_owned());
        }
        out
    }
}

/// The keeper's answer to a create past the queue (`K:working.go:83`).
fn overloaded() -> String {
    error_payload(
        503,
        r#"{"error":{"type":"server_error","code":"working_set_unavailable","message":"Working capacity unavailable; retry later."}}"#,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsupported_type_is_echoed_only_in_part() {
        let answer = |echoed: &str| {
            format!(
                r#"{{"type":"error","status":400,"error":{{"message":"unsupported websocket request type: {echoed}","type":"invalid_request_error"}}}}"#
            )
        };
        assert_eq!(unsupported_type(b"response.nope"), answer("response.nope"));
        assert_eq!(unsupported_type(&vec![b'<'; 1 << 20]), answer(&"\\u003c".repeat(64)));
    }
}
