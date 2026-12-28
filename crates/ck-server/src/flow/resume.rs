//! Resume opens a fresh reader on the committed canonical stream. It never admits a request,
//! sends upstream, or settles usage. The live and resumed readers use the same delivery.
//! A client that wants to resume after a disconnect says so in the request (`CURSOR_HEADER`);
//! the stream of any other request ends when its client leaves.
mod cursor;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use axum::extract::{Extension, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use ck_data_control::continuation::HistoryScope;
use ck_provider::codec::{self, event::Identity};
use ck_provider::exec::Caller;
use ck_stream::{Read, Terminal};
use tokio::sync::watch;

use super::{Delivery, Protocol, Runtime, Streams, Turn, rebuild, response_egress, responses_state};
use crate::http::errors::openai;

pub(super) use ck_provider::codec::gemini::response::Framing;
pub(super) use cursor::{Cursor, Units};

const STREAM_ID_HEADER: &str = "x-ck-stream-id";
/// On a response, the cursor its body starts at. On an inference request, whatever its value, it
/// asks for a stream that runs to its end when the client disconnects.
pub(super) const CURSOR_HEADER: &str = "x-ck-stream-cursor";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct StreamId([u8; 16]);

impl StreamId {
    fn random() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).expect("system randomness");
        Self(bytes)
    }

    fn header_value(self) -> HeaderValue {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = [0; 32];
        for (i, byte) in self.0.iter().enumerate() {
            text[2 * i] = HEX[usize::from(byte >> 4)];
            text[2 * i + 1] = HEX[usize::from(byte & 15)];
        }
        HeaderValue::from_bytes(&text).expect("hexadecimal digits")
    }

    fn parse(text: &[u8]) -> Option<Self> {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        if text.len() != 32 {
            return None;
        }
        let mut bytes = [0; 16];
        for (byte, [high, low]) in bytes.iter_mut().zip(text.as_chunks::<2>().0) {
            *byte = (digit(*high)? << 4) | digit(*low)?;
        }
        Some(Self(bytes))
    }
}

/// The committed stream's original egress parameters, never a rendered copy of its body.
#[derive(Clone)]
pub(super) struct Committed {
    pub(super) protocol: Protocol,
    pub(super) framing: Framing,
    pub(super) identity: Identity,
    pub(super) include_usage: bool,
    pub(super) router_precommit: bool,
    pub(super) turn: Option<Turn>,
    pub(super) shown: Option<Box<str>>,
    pub(super) streams: Arc<Streams>,
    pub(super) gate: Option<watch::Receiver<bool>>,
}

impl Committed {
    /// Observe expiry/eviction without refreshing last-read time.
    fn gone(&self) -> bool {
        self.streams.response.allocator().reserve_metadata(0).is_err()
    }

    pub(super) fn open(self, store: &ck_stream::Store, cursor: Cursor) -> codec::Result<Delivery> {
        let mut handle = self.streams.response.allocator();
        let reader = store.egress_reader(handle.id(), 0)?;
        let egress = if let Some(turn) = self.turn {
            let request = rebuild(store, &self.streams.upload, self.protocol.operation())?;
            response_egress(
                &mut handle,
                turn,
                self.protocol.operation(),
                request.view(),
                self.framing == Framing::Sse,
                self.shown.as_deref(),
            )?
        } else {
            self.protocol.egress(
                &mut handle,
                self.identity,
                self.framing,
                self.include_usage,
                self.shown.as_deref(),
            )?
        };
        Ok(Delivery {
            observation: None,
            uncommitted: None,
            handle,
            reader,
            egress,
            ended: None,
            gate: self.gate,
            native: None,
            publication: None,
            router_precommit: self.router_precommit,
            units: Some(Units::new(self.framing, cursor)),
            streams: self.streams,
        })
    }
}

/// Side index of committed deliveries only; the stream pool owns capacity and expiry.
#[derive(Default)]
pub(crate) struct Registry(Mutex<Handles>);

#[derive(Default)]
struct Handles {
    live: HashMap<StreamId, (HistoryScope, Committed)>,
    sweep_at: usize,
}

impl Registry {
    pub(super) fn register(&self, capacity: usize, owner: HistoryScope, stream: Committed) -> Option<StreamId> {
        let mut handles = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if handles.live.len() >= handles.sweep_at.min(capacity) {
            handles.live.retain(|_, (_, stream)| !stream.gone());
            handles.sweep_at = (2 * handles.live.len()).max(64);
        }
        if handles.live.len() >= capacity || stream.gone() {
            return None;
        }
        loop {
            let id = StreamId::random();
            if let std::collections::hash_map::Entry::Vacant(slot) = handles.live.entry(id) {
                slot.insert((owner, stream));
                return Some(id);
            }
        }
    }

    fn attach(&self, id: StreamId, owner: &HistoryScope) -> Option<Committed> {
        let mut handles = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (scope, stream) = handles.live.get(&id)?;
        if scope != owner {
            return None;
        }
        if stream.gone() {
            handles.live.remove(&id);
            return None;
        }
        Some(stream.clone())
    }
}

pub(crate) async fn get(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let query = query.as_deref().unwrap_or_default();
    match start(&rt, caller, query, &headers).await {
        Ok(response) => response,
        Err(failure) => failure.response(),
    }
}

pub(super) enum Failure {
    Request(&'static str),
    Gone,
    Storage,
    Defect,
}

impl Failure {
    fn response(self) -> Response {
        let (status, message, kind, code) = match self {
            Self::Request(message) => (400, message, "invalid_request_error", None),
            Self::Gone => (
                410,
                "The stream expired or does not exist.",
                "invalid_request_error",
                Some("stream.gone"),
            ),
            Self::Storage => (
                503,
                "Stream storage is exhausted.",
                "server_error",
                Some("stream.storage_exhausted"),
            ),
            Self::Defect => (500, "The stream could not be read.", "server_error", None),
        };
        openai(status, message, kind, None, code)
    }
}

impl From<codec::Error> for Failure {
    fn from(error: codec::Error) -> Self {
        match error {
            codec::Error::Storage(ck_stream::Error::Gone | ck_stream::Error::Closed) => Self::Gone,
            codec::Error::Storage(
                ck_stream::Error::StoreFull | ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_),
            ) => Self::Storage,
            _ => Self::Defect,
        }
    }
}

async fn start(rt: &Runtime, caller: Caller, query: &str, supplied: &HeaderMap) -> Result<Response, Failure> {
    let id = single(supplied, STREAM_ID_HEADER)?.ok_or(Failure::Request("X-Ck-Stream-Id is required."))?;
    // Authorize before reading a cursor or opening an egress reader.
    let id = StreamId::parse(id.as_bytes()).ok_or(Failure::Gone)?;
    let view = rt.control.view();
    let record = view.resolve(caller.principal.as_bytes()).map_err(|_| Failure::Gone)?;
    let owner = responses_state::scope(record, &caller);
    let retained = rt.stream_resumes.attach(id, &owner).ok_or(Failure::Gone)?;
    let framing = retained.framing;
    let last_event = single(supplied, "last-event-id")?;
    let after = query_cursor(query)?;
    let last_event = match last_event.filter(|_| framing == Framing::Sse) {
        Some(value) => Some(Cursor::parse(value.as_bytes()).ok_or(Failure::Request("Last-Event-ID is not a cursor."))?),
        None => None,
    };
    let cursor = match (after, last_event) {
        (Some(after), Some(last)) if after != last => {
            return Err(Failure::Request("after and Last-Event-ID name different cursors."));
        }
        (Some(cursor), _) | (None, Some(cursor)) => cursor,
        (None, None) => return Err(Failure::Request("A cursor is required.")),
    };
    if !cursor.fits(framing) {
        return Err(Failure::Request("The cursor kind does not match the stream."));
    }
    let mut replay = retained.open(rt.streams(), cursor)?;
    let first = catch_up(&mut replay).await?;
    let mut response = replay.respond(first, framing);
    headers(response.headers_mut(), id, cursor);
    Ok(response)
}

pub(super) fn headers(headers: &mut HeaderMap, id: StreamId, cursor: Cursor) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(STREAM_ID_HEADER, id.header_value());
    headers.insert(
        CURSOR_HEADER,
        HeaderValue::from_str(&cursor.to_string()).expect("cursor text"),
    );
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a HeaderValue>, Failure> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(Failure::Request("A resume header is repeated."));
    }
    Ok(first)
}

fn query_cursor(query: &str) -> Result<Option<Cursor>, Failure> {
    let mut cursor = None;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if name != "after" {
            continue;
        }
        if cursor.is_some() {
            return Err(Failure::Request("after is repeated."));
        }
        cursor = Some(Cursor::parse(value.as_bytes()).ok_or(Failure::Request("after is not a cursor."))?);
    }
    Ok(cursor)
}

/// Catch up only through the published prefix; a live reader may then wait for its next unit.
pub(super) async fn catch_up(replay: &mut Delivery) -> Result<Vec<bytes::Bytes>, Failure> {
    let mut out = Vec::new();
    while !replay.egress.typed() || !replay.units.as_ref().expect("resume cursor").reached() {
        match replay.reader.try_next() {
            Poll::Ready(Some(Read::Record(lease))) => {
                replay.wait_for_terminal(lease.record().kind).await;
                replay.advance(lease, &mut out)?;
            }
            Poll::Ready(Some(Read::Terminal(Terminal::Gone))) => return Err(Failure::Gone),
            Poll::Ready(Some(Read::Terminal(_)) | None) | Poll::Pending => {
                return Err(Failure::Request("The cursor is past the published output."));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::{Upload, local_id};
    use ck_provider::codec::event::Direction;
    use ck_stream::{Config, ManualClock, Store};
    use std::{path::PathBuf, time::Duration};

    struct Pool {
        directory: PathBuf,
        store: Store,
        clock: Arc<ManualClock>,
    }

    impl Pool {
        fn open(header_slots: u32) -> Self {
            let directory = std::env::temp_dir().join(format!("ck-stream-resume-{}", uuid::Uuid::new_v4()));
            let mut config = Config::new(directory.clone());
            config.header_slots = header_slots;
            config.cache_ttl = Duration::from_secs(60);
            let clock = Arc::new(ManualClock::default());
            let store = Store::with_clock(config, clock.clone()).unwrap();
            Self {
                directory,
                store,
                clock,
            }
        }
    }

    impl Drop for Pool {
        fn drop(&mut self) {
            let _ = self.store.shutdown();
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn committed(store: &Store) -> Committed {
        let mut request = store.create().unwrap();
        request.finish(Terminal::Done);
        let mut response = store.create_dependent(&request).unwrap();
        response.finish(Terminal::Done);
        Committed {
            protocol: Protocol::Chat,
            framing: Framing::Sse,
            identity: Identity {
                request_id: local_id(),
                stream_id: local_id(),
                attempt: 1,
                direction: Direction::Response,
            },
            include_usage: false,
            router_precommit: false,
            turn: None,
            shown: None,
            streams: Arc::new(Streams {
                response,
                upload: Arc::new(Upload(request)),
            }),
            gate: None,
        }
    }

    #[test]
    fn the_pool_expires_idle_handles_and_keeps_an_attached_reader() {
        let pool = Pool::open(4);
        let store = &pool.store;
        let clock = &pool.clock;
        let registry = Registry::default();
        let idle = registry.register(4, HistoryScope::Open, committed(store)).unwrap();
        let active = committed(store);
        let reader = store.egress_reader(active.streams.response.id(), 0).unwrap();
        let active = registry.register(4, HistoryScope::Open, active).unwrap();
        clock.advance(Duration::from_secs(61));
        store.tick().unwrap();
        assert!(registry.attach(idle, &HistoryScope::Open).is_none());
        assert!(registry.attach(active, &HistoryScope::Open).is_some());
        drop(reader);
        clock.advance(Duration::from_secs(61));
        store.tick().unwrap();
        assert!(registry.attach(active, &HistoryScope::Open).is_none());
    }

    #[test]
    fn the_pool_evicts_a_committed_handle_under_slot_pressure() {
        let pool = Pool::open(4);
        let store = &pool.store;
        let clock = &pool.clock;
        let registry = Registry::default();
        let oldest = registry.register(4, HistoryScope::Open, committed(store)).unwrap();
        clock.advance(Duration::from_secs(1));
        let next = registry.register(4, HistoryScope::Open, committed(store)).unwrap();
        clock.advance(Duration::from_secs(1));
        let newest = registry.register(4, HistoryScope::Open, committed(store)).unwrap();
        assert!(registry.attach(oldest, &HistoryScope::Open).is_none());
        assert!(registry.attach(next, &HistoryScope::Open).is_some());
        assert!(registry.attach(newest, &HistoryScope::Open).is_some());
    }
}
