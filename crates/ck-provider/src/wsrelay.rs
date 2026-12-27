//! The `/v1/ws` relay (internal/wsrelay): an AI Studio browser bridge connects over a
//! websocket and performs HTTP requests on the proxy's behalf. Each connection is a
//! session named `aistudio-<16 random characters>`; requests and their responses are
//! JSON messages correlated by ID.
//!
//! The server route owns the transport (upgrade, ping heartbeat, read deadline, frame
//! limit) and feeds frames in and out of a [`Session`]; this module owns the sessions,
//! Go's message encoding and the request bookkeeping, shared with the AI Studio executor
//! through one [`Relay`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use crate::gemini::MAX_LINE;
use crate::gostr::GoStr;
use crate::json::{self as gj, GoValue};
use crate::proxy::MAX_ERROR_BODY;
use bytes::Bytes;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};

use crate::meta_wire;

mod message;
pub use message::{HttpRequest, HttpResponse, Message, StreamEvent};
use message::{decode_chunk, decode_error, decode_response, terminal};

/// The route Go attaches the relay to (`wsrelay.Options.Path`).
pub const PATH: &str = "/v1/ws";

pub const HTTP_REQUEST: &str = "http_request";
pub const HTTP_RESPONSE: &str = "http_response";
pub const STREAM_START: &str = "stream_start";
pub const STREAM_CHUNK: &str = "stream_chunk";
pub const STREAM_END: &str = "stream_end";
pub const ERROR: &str = "error";
pub const PING: &str = "ping";
pub const PONG: &str = "pong";

/// `pendingChannelBuffer`: messages a request may hold before the reader waits.
const PENDING_BUFFER: usize = 64;

/// Frames waiting for the route to write them to the browser. A request that finds the
/// queue full fails before it reaches the browser, so it can move to another credential.
const OUT_BUFFER: usize = 64;

/// Bytes those frames may hold together: 64 MiB, the relay's inbound message limit
/// (`maxInboundMessageLen`) and the client request-body ceiling. A frame that would pass
/// it fails like a full queue.
const OUT_BYTES: usize = 64 << 20;

/// The cause sessions end with when the reader stops without an error of its own.
pub const CLOSED: &str = "websocket session closed";

/// The cause a session ends with when another takes its name. No peer can end a session with
/// it: what a browser sent stands behind a prefix in every other cause.
pub const REPLACED: &str = "replaced by new connection";

/// The error of a buffered answer past its limit ([`Relay::non_stream_into`]).
pub(crate) const TOO_LARGE: &str = "wsrelay: response exceeds its size limit";

/// Called with `(provider, None)` when a browser connects and `(provider, Some(cause))`
/// when its session ends (Go `OnConnected` / `OnDisconnected`).
pub type Observer = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;

/// The relay's sessions by provider name (`wsrelay.Manager`).
#[derive(Default)]
pub struct Relay {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    observer: Mutex<Option<Observer>>,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `randomProviderName`: `aistudio-` and 16 characters of `[a-z0-9]`.
fn random_provider_name() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let name: String = bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
        .collect();
    format!("aistudio-{name}")
}

impl Relay {
    pub fn set_observer(&self, observer: Observer) {
        *lock(&self.observer) = Some(observer);
    }

    fn observer(&self) -> Option<Observer> {
        lock(&self.observer).clone()
    }

    /// `handleWebsocket` after the upgrade: a session under a new provider name, which
    /// replaces any session of that name, then `OnConnected`. Returns the session and the
    /// frames the route must write.
    pub fn connect(self: &Arc<Self>) -> (Arc<Session>, Frames) {
        self.connect_as(random_provider_name())
    }

    /// [`Relay::connect`] under a given name (tests).
    pub fn connect_as(self: &Arc<Self>, provider: String) -> (Arc<Session>, Frames) {
        let (out, frames) = mpsc::channel(OUT_BUFFER);
        let frames = Frames(frames);
        let (closed, _) = watch::channel(false);
        let session = Arc::new(Session {
            provider: provider.go_lower(),
            relay: Arc::downgrade(self),
            out,
            out_bytes: Arc::new(Semaphore::new(OUT_BYTES)),
            closed,
            pending: Mutex::new(HashMap::new()),
        });
        let replaced = lock(&self.sessions).insert(session.provider.clone(), session.clone());
        if let Some(replaced) = replaced {
            replaced.close(REPLACED);
        }
        if let Some(observer) = self.observer() {
            observer(&session.provider, None);
        }
        (session, frames)
    }

    /// `Manager.Stop`: every session ends with "wsrelay: manager stopped".
    pub fn stop(&self) {
        let sessions: Vec<_> = lock(&self.sessions).drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.close("wsrelay: manager stopped");
        }
    }

    /// The requests the connected sessions still wait on.
    #[cfg(feature = "testing")]
    pub fn waiting(&self) -> usize {
        lock(&self.sessions).values().map(|s| lock(&s.pending).len()).sum()
    }

    /// The connected provider names.
    pub fn providers(&self) -> Vec<String> {
        lock(&self.sessions).keys().cloned().collect()
    }

    fn session(&self, provider: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).get(&provider.trim().go_lower()).cloned()
    }

    /// `Manager.Send`.
    fn send(&self, provider: &str, msg: Message) -> Result<Responses, String> {
        let session = self
            .session(provider)
            .ok_or_else(|| format!("wsrelay: provider {provider} not connected"))?;
        session.request(msg)
    }

    fn http_message(req: &HttpRequest) -> Message {
        Message {
            id: uuid::Uuid::new_v4().to_string(),
            kind: HTTP_REQUEST.into(),
            payload: Some(req.payload()),
        }
    }

    /// `Manager.NonStream`: an `http_response`, or the body of a streamed answer
    /// collected until `stream_end` (or the session closing), up to the Gemini body limit.
    pub async fn non_stream(&self, provider: &str, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.non_stream_into(provider, req, MAX_LINE, &mut Vec::new()).await
    }

    /// [`Relay::non_stream`], leaving in `body` what a failed answer had streamed. An answer of
    /// more than `limit` bytes fails with [`TOO_LARGE`]; the body of a non-2xx one is cut there,
    /// or at the limit of the other upstreams' error bodies. Either ends the relayed request.
    pub(crate) async fn non_stream_into(
        &self,
        provider: &str,
        req: &HttpRequest,
        limit: usize,
        body: &mut Vec<u8>,
    ) -> Result<HttpResponse, String> {
        let mut responses = self.send(provider, Self::http_message(req))?;
        let mut stream: Option<HttpResponse> = None;
        loop {
            let Some(msg) = responses.recv().await else {
                return match stream {
                    Some(mut resp) => {
                        resp.body = std::mem::take(body);
                        Ok(resp)
                    }
                    None => Err("wsrelay: connection closed during response".into()),
                };
            };
            match msg.kind.as_str() {
                HTTP_RESPONSE => {
                    let mut resp = decode_response(&msg);
                    if stream.is_some() && !body.is_empty() && resp.body.is_empty() {
                        resp.body = std::mem::take(body);
                    }
                    if resp.succeeded() && resp.body.len() > limit {
                        return Err(TOO_LARGE.into());
                    }
                    resp.body.truncate(resp.body_limit(limit));
                    return Ok(resp);
                }
                ERROR => return Err(decode_error(&msg)),
                STREAM_START | STREAM_CHUNK => {
                    let chunk = if msg.kind == STREAM_START {
                        stream = Some(decode_response(&msg));
                        body.clear();
                        Vec::new()
                    } else {
                        decode_chunk(&msg)
                    };
                    let resp = stream.get_or_insert_with(|| HttpResponse {
                        status: 200,
                        ..HttpResponse::default()
                    });
                    // The start's own body is no part of the answer, but it is held until the end.
                    let held = resp.body.len() + body.len();
                    let most = resp.body_limit(limit);
                    if resp.succeeded() && held + chunk.len() > most {
                        return Err(TOO_LARGE.into());
                    }
                    let room = most.saturating_sub(held);
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                    if !resp.succeeded() && chunk.len() >= room {
                        resp.body = std::mem::take(body);
                        return Ok(std::mem::take(resp));
                    }
                }
                STREAM_END => {
                    let mut resp = stream.unwrap_or(HttpResponse {
                        status: 200,
                        ..HttpResponse::default()
                    });
                    resp.body = std::mem::take(body);
                    return Ok(resp);
                }
                _ => {}
            }
        }
    }

    /// `Manager.Stream`: start, chunk, end, error and complete-response events; a
    /// closed session ends with an "wsrelay: stream closed" error event.
    pub async fn stream(&self, provider: &str, req: &HttpRequest) -> Result<mpsc::Receiver<StreamEvent>, String> {
        let mut responses = self.send(provider, Self::http_message(req))?;
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            loop {
                // A dropped receiver must free the request (dropping `responses`)
                // instead of waiting for the next upstream message.
                let next = tokio::select! {
                    next = responses.recv() => next,
                    () = tx.closed() => return,
                };
                let Some(msg) = next else {
                    let _ = tx
                        .send(StreamEvent {
                            error: Some("wsrelay: stream closed".into()),
                            ..StreamEvent::default()
                        })
                        .await;
                    return;
                };
                let event = match msg.kind.as_str() {
                    STREAM_START => {
                        let resp = decode_response(&msg);
                        StreamEvent {
                            kind: STREAM_START.into(),
                            status: resp.status,
                            headers: resp.headers,
                            ..StreamEvent::default()
                        }
                    }
                    STREAM_CHUNK => StreamEvent {
                        kind: STREAM_CHUNK.into(),
                        payload: decode_chunk(&msg),
                        ..StreamEvent::default()
                    },
                    STREAM_END => StreamEvent {
                        kind: STREAM_END.into(),
                        ..StreamEvent::default()
                    },
                    ERROR => StreamEvent {
                        kind: ERROR.into(),
                        error: Some(decode_error(&msg)),
                        ..StreamEvent::default()
                    },
                    HTTP_RESPONSE => {
                        let resp = decode_response(&msg);
                        StreamEvent {
                            kind: HTTP_RESPONSE.into(),
                            status: resp.status,
                            headers: resp.headers,
                            payload: resp.body,
                            error: None,
                        }
                    }
                    _ => continue,
                };
                let last = terminal(&event.kind);
                if tx.send(event).await.is_err() || last {
                    return;
                }
            }
        });
        Ok(rx)
    }
}

/// Resolves once `closed` reports the session ended.
pub async fn wait_closed(closed: &mut watch::Receiver<bool>) {
    let _ = closed.wait_for(|c| *c).await;
}

/// The frames a session queues for the route to write. Taking a frame returns its bytes
/// to the session's budget.
pub struct Frames(mpsc::Receiver<(String, OwnedSemaphorePermit)>);

impl Frames {
    pub async fn recv(&mut self) -> Option<String> {
        self.0.recv().await.map(|(frame, _)| frame)
    }
}

/// One connected browser (`wsrelay.session`).
pub struct Session {
    provider: String,
    relay: Weak<Relay>,
    out: mpsc::Sender<(String, OwnedSemaphorePermit)>,
    /// The bytes of [`OUT_BYTES`] the queued frames do not hold.
    out_bytes: Arc<Semaphore>,
    closed: watch::Sender<bool>,
    pending: Mutex<HashMap<String, Arc<Pending>>>,
}

/// One waiting request (`pendingRequest`): up to [`PENDING_BUFFER`] messages the
/// reader has not taken yet. Delivery, the terminal message and the session's close
/// decide under one lock, as Go's `pr.mu` serializes `deliver`, `deliverTerminal`
/// and `cancelWithError`.
#[derive(Default)]
struct Pending {
    state: Mutex<PendingState>,
    /// Signalled when a message is queued or the request ends.
    readable: Notify,
    /// Signalled to every waiting delivery when a slot frees or the request ends.
    /// Each delivery creates its `Notified` before checking the state, so
    /// `notify_waiters` cannot miss it.
    writable: Notify,
}

#[derive(Default)]
struct PendingState {
    queue: VecDeque<Message>,
    /// No more messages are accepted; the reader drains the queue and then ends.
    closed: bool,
    /// A terminal message was queued; nothing follows it, not even the close error.
    terminal: bool,
}

impl Pending {
    /// `deliver` and `deliverTerminal`: waits for a free slot, or gives up once the
    /// request has ended.
    async fn deliver(&self, msg: Message) {
        let last = terminal(&msg.kind);
        let mut msg = Some(msg);
        loop {
            let writable = self.writable.notified();
            {
                let mut state = lock(&self.state);
                if state.closed || state.terminal {
                    return;
                }
                if state.queue.len() < PENDING_BUFFER {
                    state.queue.extend(msg.take());
                    state.terminal = last;
                    drop(state);
                    self.readable.notify_one();
                    if last {
                        // Other deliveries waiting for a slot now give up.
                        self.writable.notify_waiters();
                    }
                    return;
                }
            }
            writable.await;
        }
    }

    /// `cancelWithError` (with `cause`) or `cancel`: once, the request stops taking
    /// messages. Unless a terminal message already won, the error is queued last, one
    /// past [`PENDING_BUFFER`] when the queue is full: a received message is never dropped.
    fn end(&self, cause: Option<&str>) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        state.closed = true;
        if let Some(cause) = cause.filter(|_| !state.terminal) {
            state.queue.push_back(Message {
                id: String::new(),
                kind: ERROR.into(),
                payload: Some(BTreeMap::from([(
                    "error".to_owned(),
                    GoValue::String(cause.to_owned()),
                )])),
            });
        }
        drop(state);
        self.readable.notify_one();
        self.writable.notify_waiters();
    }
}

/// The responses to one request; dropping it forgets the request (Go's context
/// cancellation).
struct Responses {
    pending: Arc<Pending>,
    session: Arc<Session>,
    id: String,
}

impl Responses {
    /// The next message, or `None` once the request has ended and its queue is empty.
    async fn recv(&mut self) -> Option<Message> {
        loop {
            let readable = self.pending.readable.notified();
            {
                let mut state = lock(&self.pending.state);
                if let Some(msg) = state.queue.pop_front() {
                    drop(state);
                    self.pending.writable.notify_waiters();
                    return Some(msg);
                }
                if state.closed || state.terminal {
                    return None;
                }
            }
            readable.await;
        }
    }
}

impl Drop for Responses {
    fn drop(&mut self) {
        lock(&self.session.pending).remove(&self.id);
        self.pending.end(None);
    }
}

impl Session {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Resolves when the session has ended; the route then stops its transport.
    pub fn closed(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// `session.send`.
    fn send(&self, msg: &Message) -> Result<(), String> {
        if self.is_closed() {
            return Err(CLOSED.into());
        }
        let frame = msg.encode();
        let not_reading = || "wsrelay: browser is not reading".to_owned();
        let bytes = u32::try_from(frame.len()).unwrap_or(u32::MAX);
        let held = self
            .out_bytes
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| not_reading())?;
        self.out.try_send((frame, held)).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => not_reading(),
            mpsc::error::TrySendError::Closed(_) => CLOSED.to_owned(),
        })
    }

    /// `session.request`.
    fn request(self: &Arc<Self>, msg: Message) -> Result<Responses, String> {
        if msg.id.is_empty() {
            return Err("wsrelay: message id is required".into());
        }
        let pending = Arc::new(Pending::default());
        {
            let mut map = lock(&self.pending);
            if map.contains_key(&msg.id) {
                return Err(format!("wsrelay: duplicate message id {}", msg.id));
            }
            map.insert(msg.id.clone(), pending.clone());
        }
        let responses = Responses {
            pending,
            session: self.clone(),
            id: msg.id.clone(),
        };
        self.send(&msg)?;
        Ok(responses)
    }

    /// One frame read from the socket (`session.run` and `dispatch`). An error ends the
    /// session with that cause. A full request buffer makes the reader wait, as Go's does.
    pub async fn receive(&self, frame: &[u8]) -> Result<(), String> {
        let msg = match Message::decode(frame) {
            Ok(msg) => msg,
            Err(e) => {
                self.close(&e);
                return Err(e);
            }
        };
        if msg.kind == PING {
            let _ = self.send(&Message {
                id: msg.id,
                kind: PONG.into(),
                payload: None,
            });
            return Ok(());
        }
        let Some(pending) = lock(&self.pending).get(&msg.id).cloned() else {
            if terminal(&msg.kind) {
                tracing::debug!(id = %msg.id, provider = %self.provider, "wsrelay: received terminal message for unknown id");
            }
            return Ok(());
        };
        let (id, last) = (msg.id.clone(), terminal(&msg.kind));
        pending.deliver(msg).await;
        // A terminal message closes the request: its receiver sees the end after it.
        if last {
            lock(&self.pending).remove(&id);
        }
        Ok(())
    }

    /// `session.cleanup`: once, every waiting request gets an error message carrying
    /// `cause` (see [`Pending::end`]), the session leaves the relay and the observer
    /// hears of it.
    pub fn close(&self, cause: &str) {
        if self.closed.send_replace(true) {
            return;
        }
        let pending: Vec<_> = lock(&self.pending).drain().map(|(_, p)| p).collect();
        for p in pending {
            p.end(Some(cause));
        }
        let Some(relay) = self.relay.upgrade() else {
            return;
        };
        {
            let mut sessions = lock(&relay.sessions);
            if sessions
                .get(&self.provider)
                .is_some_and(|s| std::ptr::eq(s.as_ref(), self))
            {
                sessions.remove(&self.provider);
            }
        }
        if let Some(observer) = relay.observer() {
            observer(&self.provider, Some(cause));
        }
    }
}

#[cfg(test)]
#[path = "wsrelay_tests.rs"]
mod tests;
