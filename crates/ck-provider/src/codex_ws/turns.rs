//! Responses WebSocket turns on the execution contract ([`Turns`]): one turn of a downstream
//! connection on the connection's pooled upstream socket.
//!
//! - Request. The frame is the upload HTTP generation encodes, shaped with the WebSocket rules
//!   (`codex_exec::Shape`, [`Call::Websocket`]) and sent as one `response.create` after the
//!   `codex_request::ws_headers` handshake. The request carries the expanded history, so the frame has no
//!   `previous_response_id` and nothing about earlier turns is kept.
//! - Responses. The body feeds frames through the Codex event rules into Responses ingress
//!   until the response ends.
//! - Failures. An `error` frame fails the attempt as `ws_error` classifies it
//!   (`tests/fixtures/codex_ws_errors.json`); a lost socket fails it with transport scope. A
//!   turn whose first frame refuses its reasoning can be resent once without those items.
//!   An upgrade the upstream refuses with 426 sent nothing, so that turn's request goes over
//!   HTTP (`CodexExecutor::generate_http`) with no socket control, as the official client
//!   falls back (codex-rs `core/src/client.rs`). HTTP has no warm-up, whose turn fails with the 426.
//! - Cancel interrupts the response in flight. Its frames can still be drained; close ends
//!   a socket that still has a response in flight.
//! - Turns come from the Responses WebSocket, so the client is always a Responses client:
//!   no Claude reasoning replay applies.
//!
//! The turn holds its connection's socket until the cancel handle and body are dropped; the next
//! turn on the connection waits for that.

use crate::rawjson;
use std::sync::{Arc, Mutex};

use crate::exec::{ExecError, FailureScope, UsageSink};
use bytes::Bytes;
use futures_util::StreamExt;
use http::HeaderMap;
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::{
    Read, Session, Target, UNEXPECTED_BINARY, Upstream, request_frame, transport, turn_error, ws_error, ws_error_body,
    ws_url,
};
use crate::codex::CodexExecutor;
use crate::codex_capture::Wire;
use crate::codex_events::{self as events, Backend, Events};
use crate::codex_exec::{CodexIngress, Shape, encode, generation, report, response_view};
use crate::codex_quota::{self, QuotaSignals};
use crate::codex_request::{self as request, Call};
use crate::codex_upload::{Upload, utf8};
use crate::exec_session::{CancelTurn, Turn, Turns};
use crate::reasoning_recover;
use crate::types::{self, Attempt, Body, Request, Streams};

impl Turns for CodexExecutor {
    type Cancel = TurnControl;

    async fn turn(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Turn<CodexIngress, TurnControl>, ExecError> {
        let (view, settings) = response_view(attempt, request)?;
        let connection = connection(request)?;
        let body = Upload::park(encode(&request.validated(), streams.request, true, attempt.model)?);
        let (shape, kept) = (Shape::new(attempt, request, &body)?, body.clone());
        let shaped = shape.generate(body, &view, &settings, Call::Websocket, &self.replay)?;
        let headers = request::ws_headers(
            &view,
            &settings,
            request.client.headers,
            &shaped.text,
            &shaped.base_model,
            shaped.cache.as_deref(),
            shape.inbound().native(),
        );
        let target = response_target(&view, attempt.cfg)?;
        let usage = request.client.usage;
        report(usage, true, &shaped.text);
        let ingress = generation(streams.response, attempt)?.with_tools(&shaped.text);
        let frame = Utf8Bytes::from(request_frame(shaped.text));
        let scratch = streams.response.allocator();
        let session = self.ws.session(connection);
        let socket = Arc::new(Socket {
            _turn: session.turn.clone().lock_owned().await,
            session,
            target,
            headers,
            wire: Wire::new(usage.capture(), attempt.credential),
            model: shaped.base_model,
            restore: shaped.optimized,
            cooling: settings.model_level_cooling,
            quota: self.quota_handle(),
        });
        let (conn, mut handshake) = match socket.connect(self, &frame).await {
            Ok(connected) => connected,
            Err(error) if error.status == 426 && !crate::exec_session::warms_up(kept.others()) => {
                let upstream = self
                    .generate_http(&shape, (view, settings), kept, Call::Stream, scratch, ingress)
                    .await?;
                return Ok(Turn { upstream, cancel: None });
            }
            Err(error) => return Err(error),
        };
        let probe = !view.api_key && reasoning_recover::has_reasoning(frame.as_bytes());
        let frames = if probe {
            let mut frames = socket.send(conn, &handshake, frame.clone(), usage).await?;
            if let Some(retry) = frames.retry(&frame, request).await {
                let (conn, headers) = socket.connect(self, &retry).await?;
                handshake = headers;
                frames = socket.send(conn, &handshake, retry, usage).await?;
            }
            frames
        } else {
            socket.send(conn, &handshake, frame, usage).await?
        };
        Ok(Turn {
            cancel: Some(TurnControl {
                line: frames.line.clone(),
            }),
            upstream: types::Upstream {
                status: 200,
                headers: handshake.unwrap_or_default(),
                body: frames.body(scratch),
                ingress,
            },
        })
    }
}

/// Keeps the turn lock across both sends and while the response is in flight.
struct Socket {
    _turn: OwnedMutexGuard<()>,
    session: Arc<Session>,
    target: Target,
    headers: HeaderMap,
    wire: Wire,
    model: String,
    restore: bool,
    cooling: bool,
    quota: Arc<QuotaSignals>,
}

impl Socket {
    async fn connect(
        &self,
        executor: &CodexExecutor,
        frame: &str,
    ) -> Result<(Arc<Upstream>, Option<HeaderMap>), ExecError> {
        self.wire.ws_request(&self.target.url, &self.headers, frame.as_bytes());
        let (conn, handshake) = executor
            .ensure(
                &self.session,
                &self.target,
                &self.headers,
                &self.model,
                self.cooling,
                Some(&self.wire),
            )
            .await?;
        if let Some(handshake) = &handshake {
            self.wire.ws_handshake(101, handshake);
            self.quota.observe(&conn.target.account, &self.model, handshake);
        }
        Ok((conn, handshake))
    }

    async fn send(
        self: &Arc<Self>,
        conn: Arc<Upstream>,
        handshake: &Option<HeaderMap>,
        frame: Utf8Bytes,
        usage: &UsageSink,
    ) -> Result<Frames, ExecError> {
        usage.round_trip_started();
        let reads = conn.activate();
        let line = Arc::new(Line {
            observed: Mutex::new(handshake.clone().unwrap_or_default()),
            socket: self.clone(),
            conn,
        });
        line.send_create(frame).await?;
        Ok(Frames {
            line,
            reads,
            first: None,
            usage: Some(usage.clone()),
            done: false,
        })
    }
}

fn response_target(view: &request::View<'_>, cfg: &ck_config::Config) -> Result<Target, ExecError> {
    let url = ws_url(&format!("{}/responses", view.base_url))?;
    Ok(Target::new(view.credential, url, cfg))
}

/// The connection a turn belongs to: its execution session.
fn connection<'a>(request: &Request<'a>) -> Result<&'a str, ExecError> {
    request
        .client
        .execution_session
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ExecError::local(
                500,
                FailureScope::Request,
                "codex websockets executor: a turn needs its connection's execution session",
            )
        })
}

/// One turn's hold on its connection's socket, shared by its control and response bodies.
struct Line {
    socket: Arc<Socket>,
    conn: Arc<Upstream>,
    /// Handshake headers plus the quota headers of the socket's events.
    observed: Mutex<HeaderMap>,
}

impl Line {
    async fn send_create(&self, frame: Utf8Bytes) -> Result<(), ExecError> {
        // Set this before sending so the reader can safely record response.created.
        self.conn.link.lock().expect("link").awaiting = true;
        self.conn.send(frame).await.inspect_err(|error| {
            self.socket.wire.ws_exec_error("send", error);
            self.close();
        })
    }

    /// Captures one upstream event and its quota headers, before names are restored.
    fn observe(&self, payload: &str) {
        self.socket.wire.ws_response(payload);
        if let Some(headers) = codex_quota::event_headers(payload) {
            let mut observed = self.observed.lock().expect("observed headers");
            codex_quota::merge(&mut observed, &headers);
            self.socket
                .quota
                .observe(&self.conn.target.account, &self.socket.model, &observed);
        }
    }

    /// Ends the socket: what it still carries cannot be told apart from a later turn's.
    fn close(&self) {
        self.socket.session.invalidate(&self.conn);
    }

    /// The socket's loss, as a turn reads it.
    fn lost(&self) -> ExecError {
        let lost = self.conn.link.lock().expect("link").lost.clone();
        lost.map_or_else(
            || transport("codex websockets executor: session read channel closed"),
            |lost| turn_error(&lost),
        )
    }
}

/// One upstream response's frames, read from the socket until its terminal.
struct Frames {
    line: Arc<Line>,
    reads: mpsc::Receiver<Read>,
    first: Option<Read>,
    /// The turn's request-side facts until the first frame.
    usage: Option<UsageSink>,
    done: bool,
}

impl Drop for Frames {
    fn drop(&mut self) {
        if !self.done {
            self.line.close();
        }
    }
}

impl Frames {
    async fn retry(&mut self, frame: &str, request: &Request<'_>) -> Option<Utf8Bytes> {
        self.first = self.reads.recv().await;
        let Some(Read::Text(payload)) = &self.first else {
            return None;
        };
        let (status, body) = ws_error_body(payload.trim())?;
        if !reasoning_recover::codex_refusal(status, body.as_bytes()) {
            return None;
        }
        let retry = reasoning_recover::resend(frame.as_bytes(), request)?;
        // Record the rejected frame and close its socket before reconnecting.
        let _ = self.next().await;
        Some(Utf8Bytes::from(utf8(retry)))
    }

    /// The response through the Codex event rules, as the attempt's upstream body.
    fn body(self, scratch: ck_stream::Writer) -> Body {
        let socket = &self.line.socket;
        let backend = Backend::Codex {
            model_level_cooling: socket.cooling,
        };
        let rules = Events::new(scratch, socket.restore, backend, None);
        let frames = futures_util::stream::unfold(self, |mut frames| async move {
            let item = frames.next().await?;
            Some((item, frames))
        });
        events::body(frames.boxed(), rules)
    }

    async fn next(&mut self) -> Option<Result<Bytes, ExecError>> {
        while !self.done {
            let frame = match self.first.take() {
                Some(frame) => Some(frame),
                None => self.reads.recv().await,
            };
            let text = match frame {
                Some(Read::Text(text)) => text,
                Some(Read::Failed(error)) => return Some(Err(self.lost(error))),
                None => {
                    let error = self.line.lost();
                    return Some(Err(self.lost(error)));
                }
            };
            let payload = text.trim();
            if payload.is_empty() {
                continue;
            }
            if let Some(usage) = self.usage.take() {
                usage.first_byte();
            }
            self.line.observe(payload);
            if let Some(error) = ws_error(payload, self.line.socket.cooling) {
                self.line.socket.wire.ws_exec_error("upstream_error", &error);
                self.done = true;
                self.line.close();
                return Some(Err(error));
            }
            match rawjson::get(payload, "type").str() {
                "response.completed" | "response.incomplete" => self.done = true,
                // The event rules fail the attempt; the socket is dropped with it.
                "response.failed" | "error" => {
                    self.done = true;
                    self.line.close();
                }
                _ => {}
            }
            return Some(Ok(Bytes::from(format!("data: {payload}\n\n"))));
        }
        None
    }

    /// The socket failed while the response was in flight; the reader already dropped it.
    fn lost(&mut self, error: ExecError) -> ExecError {
        let binary = error.body.as_ref() == UNEXPECTED_BINARY.as_bytes();
        self.line
            .socket
            .wire
            .ws_exec_error(if binary { "unexpected_binary" } else { "read" }, &error);
        self.done = true;
        error
    }
}

/// The control of one Codex turn ([`Turns::Cancel`]).
pub struct TurnControl {
    line: Arc<Line>,
}

impl CancelTurn for TurnControl {
    /// The client went away. The response live on the socket, as its reader last read it
    /// gets the transport's cancel command. If the ID has not arrived yet, the reader
    /// sends the command once it sees `response.created`.
    async fn cancel(&self) {
        let live = {
            let mut link = self.line.conn.link.lock().expect("link");
            link.interrupt = link.awaiting;
            link.live.clone()
        };
        if let Some(id) = live {
            self.line.conn.interrupt(&id).await;
        }
    }

    /// Closes the socket while a response is live on it or the turn's create awaits its
    /// `response.created`. An idle socket stays for the next turn.
    fn close(self) {
        let in_flight = {
            let link = self.line.conn.link.lock().expect("link");
            link.live.is_some() || link.awaiting
        };
        if in_flight {
            self.line.close();
        }
    }
}
