//! One Realtime WebSocket, call sideband or relayed WebRTC call's `oai-events` data channel
//! as a live session: the session runtime
//! (`crate::inference::sessions`) forwards every message as received after its admission and
//! metadata projection (`ck_translate::realtime`), and this module supplies the client side,
//! its liveness, the end log and the usage.
//!
//! - Liveness (Settled 58): a ping every `realtime.ping-interval-seconds`; the session ends
//!   when no pong arrived for `realtime.read-timeout-seconds` (only a pong extends it) or one
//!   write blocks past `realtime.write-timeout-seconds`. Pings from the client are answered by
//!   the transport.
//! - A WebRTC call has no socket liveness of its own: its peers' ICE and SCTP checks end it. Its
//!   end log carries the RTP the media relay forwarded.
//! - Every session ends with exactly one `live_session_end` log naming its cause.
//! - Usage: once the session has ended, its stream is read once; each response's and each
//!   transcription's usage is its own usage record beside the session's. A response
//!   without `response.done` usage records none. A call's sideband records no usage: the
//!   call's own data channel session records it.
//! - The client key ([`Meter`]): each `response.create` is admitted as a new request, each
//!   finished response is charged when its usage arrives, and the session ends once the key was
//!   removed, turned off or expired.

mod accounting;
mod call;
mod meter;

use accounting::settle;
pub(super) use call::run_call;
pub(super) use meter::Meter;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::client_key::Watch;
use axum::extract::ws::{self, WebSocket};
use axum::http::{HeaderMap, Method};
use bytes::Bytes;
use ck_config::Realtime;
use ck_data_control::RequestContext;
use ck_provider::codec::event::{Direction, Identity, LocalId};
use ck_provider::codec::live::Refusal;
use ck_provider::codex_live::LiveSocket;
use ck_provider::credential::Credential;
use ck_provider::exec::Caller;
use ck_provider::exec_session::{Close, Frame, FrameSink, LiveUpstream};
use ck_stream::Terminal;
use ck_translate::realtime::{self, Admission, Events, Start};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::lifecycle::{self as sessions, ClientRead, ClientWrite, End, Ended};
use super::policy;
use super::relay::Rtp;
use crate::runtime::state::Runtime;

/// Everything a session needs besides its sockets.
pub(super) struct Opened {
    pub rt: Arc<Runtime>,
    pub settings: Realtime,
    pub events: Events,
    /// The model the upstream session runs, for the usage record.
    pub upstream_model: String,
    pub credential: Arc<Credential>,
    pub call_id: Option<String>,
    pub facts: Facts,
    pub meter: Arc<Meter>,
    /// The call's end (hangup, expiry, replacement); a direct session never sees it.
    pub hangup: CancellationToken,
}

pub(super) struct Facts {
    pub request: Arc<RequestContext>,
    pub caller: Caller,
    /// The patterns of the models the key may change a session to; `None` for any.
    pub models: Option<Vec<String>>,
    pub method: Method,
    pub endpoint: String,
    pub model: String,
    pub selection: (&'static str, String),
    pub headers: HeaderMap,
    pub clock: Arc<crate::observability::api::Clock>,
}

/// Why the client side stopped, when the gateway or a hangup stopped it.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Hangup,
    /// The client key was removed, turned off or expired.
    KeyEnded,
    ReadTimeout {
        idle: Duration,
    },
    WriteTimeout {
        blocked: Duration,
    },
}

/// Liveness of the client socket, shared by its two halves and read by the end log.
#[derive(Clone, Copy, Default)]
struct Liveness {
    pings_sent: u64,
    pongs_received: u64,
    last_ping: Option<Instant>,
    last_pong: Option<Instant>,
    last_rtt: Option<Duration>,
    max_rtt: Option<Duration>,
    max_write: Duration,
    stop: Option<Stop>,
}

type Shared = Arc<Mutex<Liveness>>;
type Sink = Arc<AsyncMutex<SplitSink<WebSocket, ws::Message>>>;

fn lock(live: &Shared) -> std::sync::MutexGuard<'_, Liveness> {
    live.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes `message` to the client within the write deadline, recording how long it took.
async fn write(sink: &Sink, live: &Shared, limit: Duration, message: ws::Message) -> Result<(), ()> {
    let started = Instant::now();
    let result = tokio::time::timeout(limit, async { sink.lock().await.send(message).await }).await;
    let took = started.elapsed();
    let mut live = lock(live);
    live.max_write = live.max_write.max(took);
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(()),
        Err(_) => {
            live.stop.get_or_insert(Stop::WriteTimeout { blocked: took });
            Err(())
        }
    }
}

/// The reading half of the client socket; it also sends the pings.
struct ClientRx {
    stream: SplitStream<WebSocket>,
    sink: Sink,
    live: Shared,
    settings: Realtime,
    ping: tokio::time::Interval,
    /// Extended only by a pong.
    deadline: tokio::time::Instant,
    started: Instant,
    hangup: CancellationToken,
    /// [`Facts::models`].
    models: Option<Vec<String>>,
    key: Watch,
}

impl ClientRx {
    fn stop(&self, stop: Stop) -> Option<Frame> {
        lock(&self.live).stop.get_or_insert(stop);
        None
    }
}

impl ClientRead for ClientRx {
    async fn recv(&mut self) -> Option<Frame> {
        loop {
            tokio::select! {
                biased;
                () = self.hangup.cancelled() => return self.stop(Stop::Hangup),
                update = self.key.next() => return update.or_else(|| self.stop(Stop::KeyEnded)),
                () = tokio::time::sleep_until(self.deadline) => {
                    let since = lock(&self.live).last_pong.unwrap_or(self.started);
                    return self.stop(Stop::ReadTimeout { idle: since.elapsed() });
                }
                _ = self.ping.tick() => {
                    let sent = Instant::now();
                    let ping = ws::Message::Ping(Bytes::new());
                    write(&self.sink, &self.live, self.settings.write_timeout, ping).await.ok()?;
                    let mut live = lock(&self.live);
                    live.pings_sent += 1;
                    live.last_ping = Some(sent);
                }
                message = self.stream.next() => match message? {
                    Ok(ws::Message::Text(text)) => {
                        let Some(refusal) = policy::refused_update(self.models.as_deref(), text.as_bytes()) else {
                            return Some(Frame::Text(Bytes::from(text)));
                        };
                        let event = error_event("model_not_allowed", &refusal, Some("session.model"));
                        let message = ws::Message::Text(event.into());
                        write(&self.sink, &self.live, self.settings.write_timeout, message).await.ok()?;
                    }
                    Ok(ws::Message::Binary(data)) => return Some(Frame::Binary(data)),
                    Ok(ws::Message::Close(close)) => {
                        return Some(Frame::Close(close.map(|close| Close {
                            code: close.code,
                            reason: Bytes::from(close.reason),
                        })));
                    }
                    Ok(ws::Message::Pong(_)) => {
                        let now = Instant::now();
                        self.deadline = tokio::time::Instant::from_std(now + self.settings.read_timeout);
                        let mut live = lock(&self.live);
                        live.pongs_received += 1;
                        live.last_pong = Some(now);
                        if let Some(ping) = live.last_ping {
                            let rtt = now - ping;
                            live.last_rtt = Some(rtt);
                            live.max_rtt = Some(live.max_rtt.map_or(rtt, |max| max.max(rtt)));
                        }
                    }
                    Ok(ws::Message::Ping(_)) => {}
                    Err(_) => return None,
                },
            }
        }
    }
}

/// The writing half of the client socket.
struct ClientTx {
    sink: Sink,
    live: Shared,
    limit: Duration,
}

impl ClientWrite for ClientTx {
    async fn send(&mut self, frame: Frame) -> Result<(), ()> {
        write(&self.sink, &self.live, self.limit, client_message(frame)).await
    }

    async fn refuse(&mut self, refusal: Refusal) -> Result<(), ()> {
        let event = error_event(refusal.code, refusal.message, refusal.param);
        let message = ws::Message::Text(event.into());
        write(&self.sink, &self.live, self.limit, message).await
    }
}

fn client_message(frame: Frame) -> ws::Message {
    match frame {
        Frame::Text(text) => match ws::Utf8Bytes::try_from(text) {
            Ok(text) => ws::Message::Text(text),
            // Upstream text messages are UTF-8 the transport validated.
            Err(_) => unreachable!("upstream text frames are UTF-8"),
        },
        Frame::Binary(data) => ws::Message::Binary(data),
        Frame::Close(close) => ws::Message::Close(close.map(|close| ws::CloseFrame {
            code: close.code,
            reason: ws::Utf8Bytes::try_from(close.reason).unwrap_or_default(),
        })),
    }
}

/// The Realtime `error` server event for a refused client message.
fn error_event(code: &str, message: &str, param: Option<&str>) -> String {
    let detail = crate::http::gojson::Obj::new()
        .str("type", "invalid_request_error")
        .str("code", code)
        .str("message", message);
    let detail = match param {
        Some(param) => detail.str("param", param),
        None => detail.raw("param", "null"),
    }
    .finish();
    crate::http::gojson::Obj::new()
        .str("type", "error")
        .raw("error", &detail)
        .finish()
}

/// Runs one live session over the upgraded client socket and the open upstream socket, then
/// logs its end and records its usage.
pub(super) async fn run(opened: Opened, reserved: Reserved, downstream: WebSocket, upstream: LiveSocket) {
    let started = Instant::now();
    let settings = opened.settings;
    let (sink, stream) = downstream.split();
    let sink: Sink = Arc::new(AsyncMutex::new(sink));
    let live = Shared::default();
    let now = tokio::time::Instant::now();
    let read = ClientRx {
        stream,
        sink: sink.clone(),
        live: live.clone(),
        settings,
        ping: tokio::time::interval_at(now + settings.ping_interval, settings.ping_interval),
        deadline: now + settings.read_timeout,
        started,
        hangup: opened.hangup.clone(),
        models: opened.facts.models.clone(),
        key: opened.meter.watch(opened.events != Events::Sideband),
    };
    let write = ClientTx {
        sink: sink.clone(),
        live: live.clone(),
        limit: settings.write_timeout,
    };
    let (session_id, ended, held) = drive(&opened, reserved, upstream.into_session(), read, write).await;
    let liveness = *lock(&live);
    close_client(&sink, &ended.end, liveness.stop).await;
    let transport = Transport::Socket(liveness, settings);
    settle_and_log(opened, started, &session_id, ended, held, liveness.stop, transport).await;
}

/// Holds the first record and room for the final counters across the dial. Dropping
/// the session on a failed handshake releases both.
pub(super) struct Reserved {
    id: String,
    session: sessions::Session<realtime::Session>,
}

impl Reserved {
    /// Register before dispatch so removal during negotiation also ends the session.
    pub(super) fn register(
        &mut self,
        rt: &Runtime,
        credential: &Credential,
    ) -> Result<(), Box<axum::response::Response>> {
        self.session.removed = rt.store.live_socket(credential).ok_or_else(removed)?;
        Ok(())
    }

    pub(super) async fn connect(
        &mut self,
        rt: &Runtime,
        credential: &Credential,
        dial: impl Future<Output = Result<LiveSocket, Box<axum::response::Response>>>,
    ) -> Result<LiveSocket, Box<axum::response::Response>> {
        self.register(rt, credential)?;
        self.session
            .removed
            .run_until_cancelled(dial)
            .await
            .ok_or_else(removed)?
    }
}

fn removed() -> Box<axum::response::Response> {
    Box::new(super::live_error(503, "auth_not_found: no auth available"))
}

pub(super) fn reserve(
    rt: &Runtime,
    request: &RequestContext,
    events: Events,
    model: Option<&str>,
) -> Result<Reserved, Box<axum::response::Response>> {
    let id = format!("rt_{}", uuid::Uuid::new_v4().simple());
    match open(rt, &id, &request.id().to_string(), events, model) {
        Ok(session) => Ok(Reserved { id, session }),
        Err(ck_provider::codec::Error::Storage(ck_stream::Error::StoreFull)) => {
            request.withdraw();
            Err(Box::new(crate::flow::Protocol::Chat.busy()))
        }
        Err(error) => {
            tracing::error!(%error, "live session could not start");
            Err(Box::new(super::live_error(500, "The session could not start.")))
        }
    }
}

async fn drive<S, R, W>(
    opened: &Opened,
    reserved: Reserved,
    upstream: LiveUpstream<S>,
    read: R,
    write: W,
) -> (String, Ended, sessions::Held)
where
    S: FrameSink,
    R: ClientRead + 'static,
    W: ClientWrite + 'static,
{
    let held = reserved.session.hold();
    let session = reserved.session.metered(opened.meter.clone());
    let ended = sessions::spawn(&opened.rt, session, upstream, read, write)
        .await
        .unwrap_or_else(|_| failed(Terminal::ProducerLost));
    (reserved.id, ended, held)
}

/// How the client was connected, for the end log.
enum Transport {
    Socket(Liveness, Realtime),
    Call(Rtp),
}

/// Records the ended session's usage and writes its one end log; returns its cause.
async fn settle_and_log(
    opened: Opened,
    started: Instant,
    session_id: &str,
    ended: Ended,
    held: sessions::Held,
    stop: Option<Stop>,
    transport: Transport,
) -> &'static str {
    let Opened {
        rt,
        events,
        upstream_model,
        credential,
        call_id,
        facts,
        meter,
        ..
    } = opened;
    let (cause, initiator) = cause(&ended.end, stop);
    let record = (events != Events::Sideband).then_some((&facts, &*credential, upstream_model.as_str(), started));
    let counts = settle(&rt, record, &meter, held, ended.unpublished_usage).await;
    let close = match &ended.end {
        End::ClientClose(close) | End::UpstreamClose(close) => close.clone(),
        _ => None,
    };
    let ms = |d: Duration| d.as_millis() as u64;
    let (live, settings, rtp) = match transport {
        Transport::Socket(live, settings) => (Some(live), Some(settings), None),
        Transport::Call(rtp) => (None, None, Some(rtp)),
    };
    macro_rules! end_log {
        ($level:ident) => {
            tracing::$level!(
                request_id = %facts.request.id(),
                session_id = %session_id,
                call_id = call_id.as_deref(),
                auth_id = %credential.id,
                cause,
                initiator,
                buffered_projection_failure = ?ended.buffered_projection_failure,
                counters_failure = ?ended.counters.err(),
                close_code = close.as_ref().map(|c| u64::from(c.code)),
                duration_ms = ms(started.elapsed()),
                idle_ms = match stop { Some(Stop::ReadTimeout { idle }) => Some(ms(idle)), _ => None },
                write_blocked_ms = match stop { Some(Stop::WriteTimeout { blocked }) => Some(ms(blocked)), _ => None },
                pings_sent = live.map(|l| l.pings_sent),
                pongs_received = live.map(|l| l.pongs_received),
                last_pong_rtt_ms = live.and_then(|l| l.last_rtt).map(ms),
                max_pong_rtt_ms = live.and_then(|l| l.max_rtt).map(ms),
                max_write_ms = live.map(|l| ms(l.max_write)),
                ping_interval_s = settings.map(|s| s.ping_interval.as_secs()),
                read_timeout_s = settings.map(|s| s.read_timeout.as_secs()),
                write_timeout_s = settings.map(|s| s.write_timeout.as_secs()),
                max_sockets_per_key = settings.map(|s| s.max_sockets_per_key),
                client_messages = counts.client[0],
                client_bytes = counts.client[1],
                client_decoded_bytes = counts.client[2],
                upstream_messages = counts.upstream[0],
                upstream_bytes = counts.upstream[1],
                upstream_decoded_bytes = counts.upstream[2],
                client_rtp_packets = rtp.map(|r| r.client[0]),
                client_rtp_bytes = rtp.map(|r| r.client[1]),
                upstream_rtp_packets = rtp.map(|r| r.upstream[0]),
                upstream_rtp_bytes = rtp.map(|r| r.upstream[1]),
                "live_session_end"
            )
        };
    }
    match level(cause, ended.counters.is_err()) {
        tracing::Level::INFO => end_log!(info),
        tracing::Level::WARN => end_log!(warn),
        _ => end_log!(error),
    }
    cause
}

fn failed(terminal: Terminal) -> Ended {
    Ended {
        end: End::Failed(terminal),
        buffered_projection_failure: None,
        unpublished_usage: None,
        counters: Ok(()),
    }
}

/// Publish the start and reserve the final record before contacting the upstream.
fn open(
    rt: &Runtime,
    session_id: &str,
    request_id: &str,
    events: Events,
    model: Option<&str>,
) -> Result<sessions::Session<realtime::Session>, ck_provider::codec::Error> {
    let identity = Identity {
        request_id: LocalId::new(request_id).or_else(|_| LocalId::new(session_id))?,
        stream_id: LocalId::new(session_id)?,
        attempt: 0,
        direction: Direction::Response,
    };
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let start = Start {
        id: session_id,
        model: model.unwrap_or_default(),
        created,
    };
    let admission = Admission {
        events,
        model: model.and_then(|model| LocalId::new(model).ok()),
    };
    let mut stream = rt.streams().create()?;
    let projector = match realtime::Session::new(&mut stream, identity, &start, admission) {
        Ok(projector) => projector,
        Err(error) => {
            stream.finish(Terminal::Gone);
            return Err(error);
        }
    };
    Ok(sessions::Session::new(stream, projector)?)
}

/// Closes the client socket once the session ended: a close the peer did not already
/// exchange (Go `websocketCloseDetails`), then the closing flush.
async fn close_client(sink: &Sink, end: &End, stop: Option<Stop>) {
    let close = |code, reason: &'static str| {
        Some(ws::Message::Close(Some(ws::CloseFrame {
            code,
            reason: reason.into(),
        })))
    };
    let message = match end {
        // The transport answers a client close; the runtime forwarded the upstream's.
        End::ClientClose(_) | End::UpstreamClose(_) => None,
        // 1008 policy violation (RFC 6455 §7.4.1).
        End::ClientGone if matches!(stop, Some(Stop::KeyEnded)) => close(1008, "API key is no longer valid"),
        End::ClientGone | End::UpstreamGone => close(1000, ""),
        // 1001 going away (RFC 6455 §7.4.1).
        End::Shutdown => close(1001, ""),
        End::Failed(_) => close(1011, "relay closed"),
    };
    let closing = async {
        let mut sink = sink.lock().await;
        if let Some(message) = message {
            let _ = sink.send(message).await;
        }
        let _ = sink.close().await;
    };
    let _ = tokio::time::timeout(sessions::CLOSE_WITHIN, closing).await;
}

/// The end log's `cause` and `initiator`.
fn cause(end: &End, stop: Option<Stop>) -> (&'static str, &'static str) {
    match (end, stop) {
        (End::ClientClose(_), _) => ("client_close", "client"),
        (End::ClientGone, Some(Stop::Hangup)) => ("hangup", "client"),
        (End::ClientGone, Some(Stop::KeyEnded)) => ("key_ended", "gateway"),
        (End::ClientGone, Some(Stop::ReadTimeout { .. })) => ("client_read_timeout", "gateway"),
        (End::ClientGone, Some(Stop::WriteTimeout { .. })) => ("client_write_timeout", "gateway"),
        (End::ClientGone, None) => ("client_gone", "client"),
        (End::UpstreamClose(_), _) => ("upstream_close", "upstream"),
        (End::UpstreamGone, _) => ("upstream_gone", "upstream"),
        (End::Shutdown, _) => ("shutdown", "gateway"),
        (End::Failed(_), _) => ("relay_error", "gateway"),
    }
}

fn level(cause: &str, counters_failed: bool) -> tracing::Level {
    match cause {
        "client_close" | "upstream_close" | "hangup" | "key_ended" | "shutdown" if !counters_failed => {
            tracing::Level::INFO
        }
        "relay_error" => tracing::Level::ERROR,
        _ => tracing::Level::WARN,
    }
}

#[cfg(test)]
mod tests;
