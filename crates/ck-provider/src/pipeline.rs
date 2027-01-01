//! The runtime-owned response producer.
//!
//! After [`Execute`] returns an [`Upstream`], the producer owns the response stream's writer,
//! the upstream body and the response ingress, and drives `upstream bytes -> ResponseIngress
//! -> Writer` until a terminal record. It runs on its own task, independently of the client:
//! a slow or disconnected client never slows or stops upstream reads. It schedules
//! `flush` at the ingress `flush_deadline`.
//!
//! The producer reads back the records the ingress publishes. A `done` record ends the stream
//! with `Writer::finish(Done)`. An `error` record, from a decode failure or the upstream's own
//! error event, ends it with `UpstreamError` and fails the attempt with the record's status.
//! A local decode failure is not evidence that the credential should cool. A body error before
//! `done` has the ingress publish the upstream failure (`ResponseIngress::fail`) and ends the
//! stream with `UpstreamError` and the body error's scope. `Writer::cancelled` resolving
//! (cancel, shutdown, expiry, eviction) stops reading. A panic drops the writer, which publishes
//! `stream.producer_lost`, and a gateway defect ends the stream the same way. Nothing else ends
//! a producer: cancel goes through the allocation handle in [`Started::stream`], never through
//! task abort.
//!
//! [`start`] bounds every attempt by `requests.upstream-timeouts`: the executor must return
//! the upstream's headers within the header deadline, and the producer's body must deliver a
//! chunk within the idle deadline of the previous one and end within the attempt's total
//! deadline. On an expired deadline, the server can fail over before commitment unless a job
//! may already exist. After commitment the ingress publishes the upstream failure.
//!
//! The functions here are generic over one executor; the selector in `executors.rs` calls them
//! with the provider's implementation.

use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use crate::codec::event::Kind;
use crate::codec::{self, Capability, Operation, RequestFence, RequestView, ResponseIngress, ValidatedRequest};
use crate::exec::{ExecError, FailureScope, StreamFailure};
use ck_stream::{Lease, Read, Reader, Terminal, Writer};
use futures_util::{FutureExt, StreamExt};
use http::HeaderMap;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::exec_session::{Turn, Turns};
use crate::types::{Attempt, Body, Counted, Execute, Request, ResponseReaders, Streams, Upstream};

/// The producer task. Its output is the attempt's routing outcome: `Err` carries the
/// failure scope of an upstream that failed after answering, for the scheduler and
/// cooldown. Whether that failure may fail over is the server's commitment decision.
/// A cancel or shutdown is `Ok`: the upstream did not fail.
pub struct Producer(JoinHandle<Result<(), ProducerFailure>>);
impl Producer {
    pub fn completion(self) -> JoinHandle<Result<(), ProducerFailure>> {
        self.0
    }
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}
impl Future for Producer {
    type Output = Result<Result<(), ExecError>, tokio::task::JoinError>;
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0)
            .poll(cx)
            .map(|joined| joined.map(|r| r.map_err(|failed| failed.error)))
    }
}
#[derive(Debug)]
pub struct ProducerFailure {
    pub error: ExecError,
    pub protocol_error: Option<codec::ExplicitProtocolError>,
}
impl From<ExecError> for ProducerFailure {
    fn from(error: ExecError) -> Self {
        Self {
            error,
            protocol_error: None,
        }
    }
}
/// An attempt whose upstream answered with a success status and whose producer is running.
pub struct Started {
    pub accepted_native_stream: Option<codec::AcceptedNativeStream>,
    pub status: u16,
    /// Upstream headers; the server decides which, if any, reach the client.
    pub headers: HeaderMap,
    /// Allocation handle on the response stream (`Writer::allocator`). Response egress decodes
    /// and encodes with it while the producer runs and after it ends; `finish(Cancelled)` or
    /// `finish(Shutdown)` stops the producer, and `finish(Gone)` discards a failed attempt.
    pub stream: Writer,
    pub producer: Producer,
}

/// The capability key `executor` reaches for `attempt`.
pub fn destination<E: Execute>(executor: &E, attempt: &Attempt<'_>) -> &'static str {
    executor.capability(attempt).destination()
}

/// Re-fences the client view for this attempt's destination.
pub fn refence<'a, E: Execute>(
    executor: &E,
    attempt: &Attempt<'_>,
    view: RequestView<'a>,
) -> codec::Result<ValidatedRequest<'a>> {
    RequestFence::default().end(view, &executor.capability(attempt))
}

/// Runs the operation of `request` with `executor` and starts the producer on `response`,
/// which must come from `Store::create_dependent(upload)`; `readers` read `response` from
/// its start (the caller owns the store). An executor error is the attempt's
/// failure and ends the response stream with `Terminal::UpstreamError`, which keeps its
/// records, so the attempt's usage reader still reaches a terminal and keeps a snapshot
/// published before the failure. The caller takes an allocation handle (`Writer::allocator`)
/// before this call and discards the stream with `finish(Gone)` once its usage reader is done.
pub async fn start<E: Execute>(
    executor: &E,
    attempt: &Attempt<'_>,
    request: &mut Request<'_>,
    upload: &mut Writer,
    mut response: Writer,
    readers: ResponseReaders,
) -> Result<Started, ExecError> {
    let (published, ingress) = attach(readers);
    let timeouts = attempt.cfg.upstream_timeouts();
    let began = Instant::now();
    let operation = request.validated().view().operation;
    // A deferred Chat request may have created or polled a job before timing out.
    // It is not retried on a different credential, which could create a second one.
    let timeout_scope = match operation {
        Operation::Media(codec::Media::ChatDeferredCreate | codec::Media::ChatDeferredRetrieve) => {
            FailureScope::Request
        }
        _ => FailureScope::Transport,
    };
    let deadlines = Deadlines {
        idle: timeouts.idle,
        total: began + timeouts.total,
        scope: timeout_scope,
    };
    let streams = Streams {
        request: upload,
        response: &mut response,
        published: ingress,
    };
    // Dropping the executor at the deadline cancels its request, as a client disconnect does.
    let answered = tokio::time::timeout_at((began + timeouts.header).min(deadlines.total), async {
        match operation {
            Operation::Generate | Operation::Media(_) | Operation::AlphaSearch => {
                executor.execute(attempt, request, streams).await
            }
            Operation::Compact => executor.compact(attempt, request, streams).await,
            Operation::CountTokens => match executor.count_tokens(attempt, request, streams).await {
                Ok(Counted::Upstream(upstream)) => Ok(upstream),
                Err(error) => Err(error),
            },
        }
    })
    .await
    .unwrap_or_else(|_| Err(timed_out(Expired::Header, timeout_scope)));
    match answered {
        Ok(mut upstream) => {
            upstream.body = bounded_reply(upstream.body, request.reply_limit);
            Ok(spawn(upstream, response, published, Some(deadlines)))
        }
        Err(error) => {
            response.finish(Terminal::UpstreamError);
            Err(error)
        }
    }
}

/// [`start`] for one Responses WebSocket turn on `executor`'s upstream socket
/// ([`Turns::turn`]). The server keeps the returned cancel and calls it when the client
/// disconnects with the turn in flight.
pub async fn start_turn<E: Turns>(
    executor: &E,
    attempt: &Attempt<'_>,
    request: &mut Request<'_>,
    upload: &mut Writer,
    mut response: Writer,
    readers: ResponseReaders,
) -> Result<(Started, Option<E::Cancel>), ExecError> {
    let (published, ingress) = attach(readers);
    let streams = Streams {
        request: upload,
        response: &mut response,
        published: ingress,
    };
    match executor.turn(attempt, request, streams).await {
        // A Responses WebSocket turn keeps its socket's own liveness rules.
        Ok(Turn { upstream, cancel }) => Ok((spawn(upstream, response, published, None), cancel)),
        Err(error) => {
            response.finish(Terminal::UpstreamError);
            Err(error)
        }
    }
}

/// The producer's reader of what the ingress publishes, and the ingress's own, both resolved
/// by the caller before the upstream request.
fn attach(readers: ResponseReaders) -> (Published, ck_stream::Reader) {
    let ResponseReaders { producer, ingress } = readers;
    (
        Published {
            reader: producer,
            last: Last::Other,
        },
        ingress,
    )
}

/// The body deadlines of one attempt.
#[derive(Clone, Copy)]
struct Deadlines {
    /// Between two body chunks.
    idle: Duration,
    /// When the attempt's total time runs out.
    total: Instant,
    scope: FailureScope,
}

impl Deadlines {
    /// When the body expires if its last chunk came at `last`, and which deadline that is.
    fn next(self, last: Instant) -> (Instant, Expired) {
        let idle = last + self.idle;
        if idle < self.total {
            (idle, Expired::Idle)
        } else {
            (self.total, Expired::Total)
        }
    }
}

/// Which upstream deadline expired.
#[derive(Clone, Copy, Debug)]
enum Expired {
    Header,
    Idle,
    Total,
}

impl Expired {
    fn message(self) -> &'static str {
        match self {
            Self::Header => "upstream sent no response headers in time",
            Self::Idle => "upstream stream idle timeout",
            Self::Total => "upstream attempt exceeded its time limit",
        }
    }
}

/// An expired deadline: a transport fault, which fails over before commitment and cools no
/// credential.
fn timed_out(expired: Expired, scope: FailureScope) -> ExecError {
    ExecError::local(504, scope, expired.message())
}

/// The failure of a private exchange whose reply passes its limit.
pub(crate) fn reply_too_large() -> ExecError {
    ExecError::local(
        502,
        FailureScope::Request,
        "private upstream reply exceeds its byte limit",
    )
}

/// Reject a chunk before either ingress or error-body collection can retain it.
pub(crate) fn bounded_reply(body: Body, limit: Option<usize>) -> Body {
    let Some(mut remaining) = limit else { return body };
    Box::pin(body.map(move |chunk| {
        let chunk = chunk?;
        remaining = remaining.checked_sub(chunk.len()).ok_or_else(reply_too_large)?;
        Ok(chunk)
    }))
}

/// Starts the producer of an upstream that answered.
fn spawn<I: ResponseIngress + Send + 'static>(
    upstream: Upstream<I>,
    response: Writer,
    published: Published,
    deadlines: Option<Deadlines>,
) -> Started {
    Started {
        accepted_native_stream: upstream.ingress.accepted_native_stream(),
        status: upstream.status,
        headers: upstream.headers,
        stream: response.allocator(),
        producer: Producer(tokio::spawn(produce(
            upstream.body,
            upstream.ingress,
            response,
            published,
            deadlines,
        ))),
    }
}

/// What refuses a count on a destination without a token-counting endpoint (there is no
/// local tokenizer).
pub const LOCAL_COUNT: &str = "this account has no token-counting endpoint";

/// The refusal of a count on a destination without a token-counting endpoint.
pub fn local_count_refused() -> ExecError {
    ExecError::local(400, FailureScope::Request, LOCAL_COUNT)
}

/// Whether `error` is the refusal of a count on a destination without a token-counting endpoint.
pub fn refused_local_count(error: &ExecError) -> bool {
    error.status == 400 && error.scope == FailureScope::Request && error.headers.is_empty() && error.body == LOCAL_COUNT
}

/// Feeds `body` into `ingress` until the ingress publishes a terminal record or the stream
/// stops. A due flush deadline is served before any wait, so a ready body cannot postpone
/// it; a stopped stream goes before the body, and so does an expired upstream deadline.
/// While the ingress holds payload, a client egress reader waiting at the published end
/// flushes it at once (`Writer::demand`). A flush for a wait publishes nothing while the held
/// payload is incomplete; new input then lets the same wait demand again, so each input step
/// costs at most one such flush.
async fn produce<I: ResponseIngress>(
    mut body: Body,
    mut ingress: I,
    mut writer: Writer,
    mut published: Published,
    deadlines: Option<Deadlines>,
) -> Result<(), ProducerFailure> {
    let mut stopped = pin!(writer.cancelled());
    let mut last = Instant::now();
    let mut served = 0;
    loop {
        let flush = match ingress.flush_deadline() {
            Some(deadline) if deadline <= writer.now() => {
                let flushed = ingress.flush(&mut writer);
                if let Some(outcome) = settle(
                    flushed,
                    ingress.explicit_protocol_error(),
                    false,
                    &mut writer,
                    &mut published,
                )
                .await
                {
                    return outcome;
                }
                continue;
            }
            deadline => deadline.map(|deadline| deadline.saturating_duration_since(writer.now())),
        };
        let (step, ended) = tokio::select! {
            biased;
            terminal = &mut stopped => return stopped_outcome(terminal).map_err(Into::into),
            expired = expiry(deadlines.map(|deadlines| deadlines.next(last))) => {
                let scope = deadlines.map_or(FailureScope::Transport, |d| d.scope);
                tracing::warn!("{}", expired.message());
                return cut(ingress, writer, timed_out(expired, scope)).await.map_err(Into::into);
            }
            () = until(flush) => (ingress.flush(&mut writer), false),
            waits = writer.demand(served), if flush.is_some() => {
                served = waits;
                (ingress.flush(&mut writer), false)
            }
            chunk = body.next() => match chunk {
                Some(Ok(bytes)) => {
                    last = Instant::now();
                    served = 0;
                    (ingress.advance(&mut writer, &bytes), false)
                }
                // Settling after every call returns at `done`, so the response is incomplete.
                Some(Err(error)) => return cut(ingress, writer, error).await.map_err(Into::into),
                None => (ingress.finish(&mut writer), true),
            },
        };
        if let Some(outcome) = settle(
            step,
            ingress.explicit_protocol_error(),
            ended,
            &mut writer,
            &mut published,
        )
        .await
        {
            return outcome;
        }
    }
}

/// The upstream body failed before `done`: the ingress publishes the upstream failure
/// without completing the response, and the attempt fails with the body error's own scope.
async fn cut<I: ResponseIngress>(mut ingress: I, mut writer: Writer, error: ExecError) -> Result<(), ExecError> {
    match ingress.body_failed(&mut writer, &error) {
        Ok(()) => {
            writer.finish(Terminal::UpstreamError);
            Err(error)
        }
        Err(codec::Error::Storage(failure)) => storage(&mut writer, failure).await,
        Err(_) => Err(defect(&mut writer)),
    }
}

/// Sleeps until the body deadline `next` and names it; pending without one.
async fn expiry(next: Option<(Instant, Expired)>) -> Expired {
    match next {
        Some((at, expired)) => {
            tokio::time::sleep_until(at).await;
            expired
        }
        None => std::future::pending().await,
    }
}

/// Sleeps `delay` (store-clock time left to a flush deadline); pending without one.
async fn until(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}

/// Decides from one ingress call and the records it published whether the producer ends.
///
/// - `done` published: the response is complete; input refused after it is not part of it.
/// - `error` published: the attempt failed. A local decode error, unlike an upstream
///   failure, says nothing about the credential.
/// - Storage failures end the stream as `storage` maps them.
/// - A refusal or an ended input without a terminal record is a gateway defect.
async fn settle(
    step: codec::Result<()>,
    protocol_error: Option<codec::ExplicitProtocolError>,
    ended: bool,
    writer: &mut Writer,
    published: &mut Published,
) -> Option<Result<(), ProducerFailure>> {
    if let Err(codec::Error::Storage(error)) = step {
        return Some(storage(writer, error).await.map_err(Into::into));
    }
    match published.read() {
        Last::Done => {
            if step.is_err() {
                tracing::warn!("upstream input after the completion boundary ignored");
            }
            writer.finish(Terminal::Done);
            Some(Ok(()))
        }
        Last::Error(decoded) => {
            writer.finish(Terminal::UpstreamError);
            Some(Err(match decoded {
                Some(mut error) => {
                    // A reported failure can stop parsing too. EOF before the response's
                    // completion boundary is still a cut stream, not a decode failure.
                    if error.scope == FailureScope::Credential
                        && error.reported_error.is_none()
                        && step.is_err()
                        && !(ended && matches!(step, Err(codec::Error::Truncated)))
                    {
                        error.scope = FailureScope::ResponseDecode;
                    }
                    ProducerFailure {
                        error,
                        protocol_error: step
                            .ok()
                            .and(protocol_error)
                            .filter(|_| writer.cancelled().now_or_never() == Some(Terminal::UpstreamError)),
                    }
                }
                None => defective().into(),
            }))
        }
        Last::Other if step.is_err() || ended => Some(Err(defect(writer).into())),
        Last::Other => None,
    }
}

/// The ingress's published records, read back from the response stream as they commit, so
/// the producer learns which terminal record the ingress chose.
struct Published {
    reader: Reader,
    last: Last,
}

enum Last {
    Done,
    Error(Option<ExecError>),
    Other,
}

impl Published {
    /// The last record published so far.
    fn read(&mut self) -> Last {
        while let Poll::Ready(Some(Read::Record(lease))) = self.reader.try_next() {
            let kind = lease.record().kind;
            self.last = if kind == Kind::Done as u32 {
                Last::Done
            } else if kind == Kind::Error as u32 {
                Last::Error(failure(&lease))
            } else {
                Last::Other
            };
        }
        std::mem::replace(&mut self.last, Last::Other)
    }
}

/// The routing outcome an `error` record states: its status, and its scope mapped to the
/// scheduler's. An unreadable record is a gateway defect.
fn failure(lease: &Lease) -> Option<ExecError> {
    #[derive(serde::Deserialize)]
    struct Failure {
        status: u16,
        scope: String,
        message: String,
        reported_error: Option<Box<crate::reported_error::ReportedError>>,
    }
    let mut record = Vec::with_capacity(lease.record().len() as usize);
    let visited = lease.visit(|chunk| record.extend_from_slice(chunk));
    let failure = record
        .windows(6)
        .position(|window| window == b"data: ")
        .and_then(|at| serde_json::from_slice::<Failure>(record[at + 6..].trim_ascii_end()).ok());
    match (visited, failure) {
        (Ok(()), Some(failure)) => {
            let scope = match failure.scope.as_str() {
                "upstream" => crate::upstream::scope_for(failure.status),
                _ => FailureScope::Request,
            };
            let mut error = ExecError::local(failure.status, scope, failure.message);
            error.reported_error = failure.reported_error;
            Some(error)
        }
        _ => None,
    }
}

/// The outcome of a storage failure while the producer runs. ck-stream already ended
/// the stream on exhaustion, I/O failure and invalidation.
async fn storage(writer: &mut Writer, error: ck_stream::Error) -> Result<(), ExecError> {
    match error {
        // The stream already has a terminal; its row applies.
        ck_stream::Error::Closed => stopped_outcome(writer.cancelled().await),
        ck_stream::Error::InvalidPosition | ck_stream::Error::InvalidRecord | ck_stream::Error::IncompleteRecord => {
            Err(defect(writer))
        }
        error => Err(ExecError::stored(&error)),
    }
}

/// The routing outcome of a stream another party ended.
fn stopped_outcome(terminal: Terminal) -> Result<(), ExecError> {
    match terminal {
        Terminal::Done | Terminal::Cancelled | Terminal::ClientDisconnected | Terminal::Shutdown => Ok(()),
        Terminal::Gone => Err(ExecError::stream(StreamFailure::Gone)),
        Terminal::StorageExhausted => Err(ExecError::stream(StreamFailure::StorageExhausted)),
        Terminal::UpstreamError | Terminal::ProducerLost => Err(defective()),
    }
}

/// A gateway defect after the producer started ends the stream as producer lost.
fn defect(writer: &mut Writer) -> ExecError {
    writer.finish(Terminal::ProducerLost);
    defective()
}

/// A gateway defect: 500, never failed over, unlike a producer panic's 502.
fn defective() -> ExecError {
    ExecError::stream(StreamFailure::Defect)
}
