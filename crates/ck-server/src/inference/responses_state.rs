//! The HTTP and stream adapters for the local Responses index.

use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Extension, Path, State};
use axum::response::Response;
use ck_data_control::KeyRecord;
use ck_data_control::continuation::{
    Action, HistoryScope, Index, NativeBinding, Pending, Phase, Resource, ResponseId, Retained, SocketKey,
};
use ck_provider::codec::{
    self, Operation, OwnedRequest,
    document::{Document, Value},
    event::{Identity, LocalId},
    provenance,
};
use ck_provider::exec::Caller;
use ck_stream::{Store, Writer};
use ck_translate::responses::history::{self, Stored};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::http::body_limit::Limit;
use crate::{Runtime, flow};

pub(crate) type Responses = Index<StoredTurn, CancellationToken>;

pub(crate) fn scope(record: KeyRecord<'_>, caller: &Caller) -> HistoryScope {
    match record {
        KeyRecord::Open => HistoryScope::Open,
        KeyRecord::Key(_) => HistoryScope::Key(Sha256::digest(caller.principal.as_bytes()).into()),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Turn {
    pub id: ResponseId,
    pub stored: bool,
    pub background: bool,
    pub previous: Option<ResponseId>,
    /// `generate: false`: a socket's client prepares its next turn and asks for no answer.
    pub warm_up: bool,
}
impl Turn {
    pub(crate) fn local_id(self) -> LocalId {
        LocalId::new(&self.id.text()).expect("37 ASCII bytes")
    }
}

#[derive(Clone)]
pub(crate) struct StoredTurn {
    pub streams: Arc<flow::Streams>,
    pub turn: Turn,
    pub shown: Option<Box<str>>,
    pub provider: Arc<str>,
    pub credential: Arc<str>,
}
impl Retained for StoredTurn {
    fn gone(&self) -> bool {
        self.streams.request().allocator().reserve_metadata(0).is_err()
            || self.streams.response.allocator().reserve_metadata(0).is_err()
    }
}

/// How a committed turn gets its entry in the index.
pub(crate) enum Claim {
    /// Its entry stays unseen until the turn is published.
    Reserve,
    /// The queued background turn has its entry already.
    Queued,
    /// A streamed background turn: its client learns the ID with the first bytes, and may read
    /// and cancel the turn from then on.
    Running { model: Box<str>, cancel: CancellationToken },
}

/// `reserve` and `ended` can arrive in either order. Only the committed, completed attempt
/// publishes. The shared debit gate opens after `ended`, so its terminal sees the publication.
pub(crate) struct Publication {
    index: Arc<Responses>,
    capacity: usize,
    claim: Claim,
    owner: HistoryScope,
    stored: StoredTurn,
    socket: Option<Arc<SocketKey>>,
    progress: Mutex<Progress>,
}
#[derive(Default)]
struct Progress {
    reserved: bool,
    ended: Option<bool>,
    binding: Option<NativeBinding>,
}
impl Publication {
    pub fn new(
        rt: &Runtime,
        owner: HistoryScope,
        stored: StoredTurn,
        claim: Claim,
        socket: Option<Arc<SocketKey>>,
    ) -> Self {
        Self {
            index: rt.responses.clone(),
            capacity: rt.streams.limits().header_slots as usize,
            claim,
            owner,
            stored,
            socket,
            progress: Mutex::new(Progress::default()),
        }
    }

    pub fn reserve(&self) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        if progress.reserved || progress.ended == Some(false) {
            return;
        }
        let id = self.stored.turn.id;
        progress.reserved = match &self.claim {
            Claim::Running { model, cancel } => {
                let info = running(model, now());
                self.index
                    .start(self.capacity, id, self.owner.clone(), info, cancel.clone())
            }
            claim => self.index.reserve(self.capacity, id, matches!(claim, Claim::Queued)),
        };
        if progress.reserved && progress.ended == Some(true) {
            self.fill(progress.binding.take());
            progress.reserved = false;
        }
    }

    pub fn ended(&self, done: bool, binding: Option<NativeBinding>) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        progress.ended = Some(done);
        progress.binding = binding;
        if progress.reserved {
            if done {
                self.fill(progress.binding.take());
            } else {
                self.index.release(self.stored.turn.id);
            }
            progress.reserved = false;
        }
    }

    fn fill(&self, binding: Option<NativeBinding>) {
        self.index.fill(
            self.stored.turn.id,
            self.owner.clone(),
            self.stored.clone(),
            self.stored.turn.background,
            self.socket.as_deref(),
            binding,
        );
    }
}
impl Drop for Publication {
    fn drop(&mut self) {
        if self.progress.get_mut().unwrap_or_else(PoisonError::into_inner).reserved {
            self.index.release(self.stored.turn.id);
        }
    }
}

/// Decode the retention controls once; replace the upload with a fully expanded, canonical
/// request if its exact history scope owns the previous turn.
pub(crate) fn begin(
    rt: &Runtime,
    owner: &HistoryScope,
    socket: Option<&SocketKey>,
    upload: &mut Writer,
    owned: &mut OwnedRequest,
    identity: Identity,
    config: &ck_config::Config,
) -> Result<Option<Turn>, Refused> {
    let doc = &owned.document;
    let x = doc.required(doc.root(), "x_ck").map_err(|_| Refused::Defect)?;
    if conversation(doc, x).map_err(|_| Refused::Defect)? {
        return Err(Refused::Conversation);
    }
    // A count skips retention/background policy, but still resolves the same scoped inputs.
    let mut turn = if owned.operation == Operation::CountTokens {
        None
    } else {
        Some(new_turn(owned, x, socket.is_some(), config)?)
    };
    if let Some(previous) = previous(doc, x).map_err(|_| Refused::Defect)? {
        let id = previous.ok_or(Refused::NotFound)?;
        let found = rt.responses.lookup(owner, id, socket).ok_or(Refused::NotFound)?;
        let mut target = rt.streams.create().map_err(stored_error)?;
        let mut request = found.streams.request().allocator();
        let mut response = found.streams.response.allocator();
        let expanded = (|| {
            let mut request_records = rt.streams.reader(request.id(), 0)?;
            let mut response_records = rt.streams.reader(response.id(), 0)?;
            history::expand(
                &mut target,
                identity,
                owned.view(),
                Stored {
                    request: (&mut request, &mut request_records),
                    response: (&mut response, &mut response_records),
                    producer: provenance::Producer {
                        provider: &found.provider,
                        credential: &found.credential,
                    },
                },
            )?;
            read(&rt.streams, &mut target, owned.operation)
        })();
        match expanded {
            Ok(expanded) => {
                std::mem::replace(upload, target).finish(ck_stream::Terminal::Gone);
                *owned = expanded;
                if owned.operation == Operation::Generate
                    && let Some(turn) = &mut turn
                {
                    turn.previous = Some(id);
                }
            }
            Err(error) => {
                target.finish(ck_stream::Terminal::Gone);
                return Err(match error {
                    codec::Error::Storage(error) => stored_error(error),
                    codec::Error::Unsupported | codec::Error::Schema => Refused::Unsupported,
                    _ => Refused::Defect,
                });
            }
        }
    }
    Ok(turn)
}

/// The turn the request starts, under its own and the configured retention controls. Only a
/// `socket` has warm-ups.
fn new_turn(owned: &OwnedRequest, x: usize, socket: bool, config: &ck_config::Config) -> Result<Turn, Refused> {
    let doc = &owned.document;
    let warm_up = flow::warm_up::asked(owned).map_err(|_| Refused::Defect)?;
    if warm_up && !socket {
        return Err(Refused::WarmUp);
    }
    let keep = config
        .document
        .get("responses")
        .and_then(|v| v.get("ignore-client-store-false"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let stored = keep
        || !matches!(
            doc.member(doc.root(), "store")
                .map_err(|_| Refused::Defect)?
                .map(|i| doc.node(i).map(|n| n.value)),
            Some(Ok(Value::Bool(false)))
        );
    let background = asks_background(doc, x).map_err(|_| Refused::Defect)?;
    if background && !stored {
        return Err(Refused::Background);
    }
    Ok(Turn {
        id: ResponseId::random(),
        stored,
        background,
        previous: None,
        warm_up,
    })
}

fn read(store: &Store, writer: &mut Writer, operation: Operation) -> codec::Result<OwnedRequest> {
    let mut records = store.reader(writer.id(), 0)?;
    let (document, media) = codec::chat::request::read_request(writer, &mut records)?;
    Ok(OwnedRequest {
        document,
        media,
        operation,
    })
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn running(model: &str, created_at: u64) -> Pending {
    Pending {
        model: model.into(),
        created_at,
        state: Phase::Running,
    }
}

pub(crate) fn background(
    rt: &Runtime,
    scope: HistoryScope,
    turn: Turn,
    model: &str,
    cancel: CancellationToken,
) -> Result<Response, Refused> {
    let created_at = now();
    let info = running(model, created_at);
    if !rt
        .responses
        .start(rt.streams.limits().header_slots as usize, turn.id, scope, info, cancel)
    {
        return Err(Refused::Storage);
    }
    Ok(pending(turn.id, model, created_at, "queued"))
}

pub(crate) const CODEX_PATH: &str = "/backend-api/codex/responses";

pub(crate) async fn create(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    matched: axum::extract::MatchedPath,
    headers: axum::http::HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let protocol = flow::Protocol::Responses {
        codex: matched.as_str() == CODEX_PATH,
    };
    flow::handle(protocol, None, rt, caller, headers, limit, req).await
}

pub(crate) async fn retrieve(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Extension(snapshot): Extension<crate::runtime::config_publication::RoutingSnapshot>,
    Path(id): Path<String>,
) -> Response {
    answer(&rt, &snapshot.view, caller, &id, Action::Get).await
}
pub(crate) async fn delete(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Extension(snapshot): Extension<crate::runtime::config_publication::RoutingSnapshot>,
    Path(id): Path<String>,
) -> Response {
    answer(&rt, &snapshot.view, caller, &id, Action::Delete).await
}
pub(crate) async fn cancel(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Extension(snapshot): Extension<crate::runtime::config_publication::RoutingSnapshot>,
    Path(id): Path<String>,
) -> Response {
    answer(&rt, &snapshot.view, caller, &id, Action::Cancel).await
}
async fn answer(rt: &Runtime, view: &ck_data_control::View, caller: Caller, text: &str, action: Action) -> Response {
    let found = view.resolve(caller.principal.as_bytes()).ok().and_then(|record| {
        let id = ResponseId::parse(text)?;
        Some((id, rt.responses.resource(&scope(record, &caller), id, action)?))
    });
    let Some((id, resource)) = found else {
        return not_found();
    };
    match resource {
        Resource::Pending(info, cancel) => {
            if let Some(cancel) = cancel {
                cancel.cancel();
            }
            let status = match info.state {
                Phase::Running => "in_progress",
                Phase::Failed => "failed",
                Phase::Cancelled => "cancelled",
            };
            pending(id, &info.model, info.created_at, status)
        }
        Resource::Stored(stored) => flow::retrieve_response(rt, stored).await.unwrap_or_else(not_found),
        Resource::Deleted(cancel) => {
            if let Some(cancel) = cancel {
                cancel.cancel();
            }
            let body = crate::http::gojson::Obj::new()
                .str("id", &id.text())
                .str("object", "response")
                .raw("deleted", "true")
                .finish();
            crate::http::respond::gin_json(200, body)
        }
        Resource::NotBackground => error(400, "Only a background response can be cancelled."),
    }
}
pub enum Refused {
    /// `conversation` is not served (owner ruling).
    Conversation,
    /// `previous_response_id` names nothing this caller may continue.
    NotFound,
    /// `background` with `store: false`: nothing could retrieve the response.
    Background,
    /// `generate: false` over HTTP, which has no connection to prepare.
    WarmUp,
    /// The stored turn holds what a continuation cannot carry back, such as media.
    Unsupported,
    /// The expanded request exceeds stream storage.
    Storage,
    Defect,
}

impl Refused {
    /// The client's answer, in the Responses error shape.
    pub fn response(&self) -> Response {
        let (status, body) = self.parts();
        crate::http::respond::gin_json(status, body)
    }

    fn parts(&self) -> (u16, String) {
        let (status, message, kind, param, code) = match self {
            Self::Conversation => (
                400,
                "The conversation parameter is not supported; continue with previous_response_id or send the full input.",
                "invalid_request_error",
                "conversation",
                "unsupported_parameter",
            ),
            Self::NotFound => (
                400,
                "The previous response was not found; send the full conversation input without previous_response_id.",
                "invalid_request_error",
                "previous_response_id",
                "previous_response_not_found",
            ),
            Self::Background => (
                400,
                "A background response must be stored; send store: true or leave background unset.",
                "invalid_request_error",
                "background",
                "unsupported_parameter",
            ),
            Self::WarmUp => (
                400,
                "generate: false is accepted only on the Responses WebSocket; send the request without generate.",
                "invalid_request_error",
                "generate",
                "unsupported_parameter",
            ),
            Self::Unsupported => (
                400,
                "The previous response cannot be continued; send the full conversation input without previous_response_id.",
                "invalid_request_error",
                "previous_response_id",
                "unsupported_value",
            ),
            Self::Storage => (
                503,
                "Stream storage is exhausted.",
                "server_error",
                "previous_response_id",
                "stream.storage_exhausted",
            ),
            Self::Defect => (
                500,
                "The request could not be prepared.",
                "server_error",
                "",
                "server_error",
            ),
        };
        let mut detail = crate::http::gojson::Obj::new()
            .str("message", message)
            .str("type", kind);
        detail = if param.is_empty() {
            detail.raw("param", "null")
        } else {
            detail.str("param", param)
        };
        let detail = detail.str("code", code).finish();
        (status, crate::http::gojson::Obj::new().raw("error", &detail).finish())
    }
}

fn stored_error(error: ck_stream::Error) -> Refused {
    match error {
        ck_stream::Error::Gone => Refused::NotFound,
        ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_) => Refused::Storage,
        _ => Refused::Defect,
    }
}

/// The Responses provider parameter `name`, if the request names it.
fn responses_parameter(doc: &Document, x: usize, name: &str) -> codec::Result<Option<usize>> {
    let Some(responses) = doc
        .member(x, "provider_parameters")?
        .map(|providers| doc.member(providers, "responses"))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    doc.member(responses, name)
}

/// Whether the request names a `conversation`.
fn conversation(doc: &Document, x: usize) -> codec::Result<bool> {
    Ok(match responses_parameter(doc, x, "conversation")? {
        Some(value) => !matches!(doc.node(value)?.value, Value::Null),
        None => false,
    })
}

/// Removes `background` from the request every candidate gets, the first decode and every
/// document an attempt rebuilds from the request stream: cooker runs a background turn itself,
/// and the upstream serves an ordinary one, streamed or not as its transport needs.
pub fn withdraw_background(doc: &mut Document) -> codec::Result<()> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(());
    };
    let Some(providers) = doc.member(x, "provider_parameters")? else {
        return Ok(());
    };
    let Some(responses) = doc.member(providers, "responses")? else {
        return Ok(());
    };
    doc.remove(responses, "background")?;
    if doc.node(responses)?.first.is_none() {
        doc.remove(providers, "responses")?;
    }
    if doc.node(providers)?.first.is_none() {
        doc.remove(x, "provider_parameters")?;
    }
    Ok(())
}

/// Whether the request asks for `background: true`.
fn asks_background(doc: &Document, x: usize) -> codec::Result<bool> {
    Ok(match responses_parameter(doc, x, "background")? {
        Some(value) => matches!(doc.node(value)?.value, Value::Bool(true)),
        None => false,
    })
}

/// The `previous_response_id` the request continues: `None` without one, `Some(None)` for an id
/// cooker never issues.
fn previous(doc: &Document, x: usize) -> codec::Result<Option<Option<ResponseId>>> {
    let Some(id) = doc
        .member(x, "session")?
        .map(|session| doc.member(session, "previous_response_id"))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    if matches!(doc.node(id)?.value, Value::Null) {
        return Ok(None);
    }
    let mut text = String::new();
    let mut chars = doc.chars(id)?;
    while let Some(c) = chars.next_scalar()? {
        if text.len() > 64 {
            return Ok(Some(None));
        }
        text.push(c);
    }
    Ok(Some(ResponseId::parse(&text)))
}

fn pending(id: ResponseId, model: &str, created_at: u64, status: &str) -> Response {
    let error = if status == "failed" {
        r#"{"code":"server_error","message":"Response failed"}"#
    } else {
        "null"
    };
    let body = crate::http::gojson::Obj::new()
        .str("id", &id.text())
        .str("object", "response")
        .raw("created_at", &created_at.to_string())
        .str("status", status)
        .raw("background", "true")
        .raw("error", error)
        .raw("incomplete_details", "null")
        .str("model", model)
        .raw("output", "[]")
        .raw("store", "true")
        .finish();
    crate::http::respond::gin_json(200, body)
}

/// Every id the caller cannot see gets this answer, which repeats nothing of the request.
fn not_found() -> Response {
    error(404, "The response was not found.")
}

fn error(status: u16, message: &str) -> Response {
    let detail = crate::http::gojson::Obj::new()
        .str("message", message)
        .str("type", "invalid_request_error")
        .raw("param", "null")
        .raw("code", "null")
        .finish();
    crate::http::respond::gin_json(status, crate::http::gojson::Obj::new().raw("error", &detail).finish())
}

#[cfg(test)]
mod tests;
