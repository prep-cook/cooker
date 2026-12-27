//! Shared HTTP inference flow: admission, routing, attempts, settlement and delivery.
//!
//! The handler extracts the client key and runs early admission before it reads one body
//! byte; a refusal answers at once. After admission it reads and decodes the body, checks that
//! the key may use the models it names and closes the client fence. Then it resolves the
//! request's session and conversation prefix, matches the route in the registry, builds the
//! candidates and runs the attempts: each pick goes through data control's `Selector`, each
//! attempt is re-fenced for its own target and handed to its own service-owned finalizer,
//! spawned on the server's [`TaskTracker`]. The handler waits only for the attempt's start and
//! its first deliverable byte. A failure before that byte moves to the next candidate, in retry
//! rounds; none after it does.
//!
//! Each finalizer owns its attempt from the upstream request on: it runs `pipeline::start`,
//! awaits the producer, reads the last canonical usage snapshot with its own reader, settles
//! once through data control with the attempt's own completion, writes the attempt's log
//! line and only then releases its guards (its hold of the request ID and its share of the
//! streams). A client that disconnects drops its reader and its share of the streams and
//! cancels the attempt, unless the request runs without it (`Call::outlives_client`). A socket's
//! turn and a request of a key with a quota are first read on for their usage (`Run::drains`).
//! Either way the finalizer settles exactly once, with the usage reported so far. The order is
//! producer end, usage read, one settlement, then release; streams are discarded with
//! `Terminal::Gone` only after settlement.
//!
//! The client's completion waits for the in-memory debit of the attempt that committed:
//! its finalizer opens that attempt's settlement gate once data control
//! settled it, and delivery passes that gate before it encodes the response's `done` record
//! (the `[DONE]` frame, or the whole buffered body), as the old `Replay` passed the index
//! publication's gate. Ordinary content never waits, the gate never waits for the quota file,
//! and the usage reader never waits for the client, so there is no cycle. An attempt that
//! failed before commitment reports its outcome only after its settlement (old
//! `settle_spawn`), and its result goes back to selection before the next pick.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ck_config::Config;
use ck_config::gostr::GoStr;
use ck_data_control::select::{AcquireError, Candidate, Outcome as Selected, Picked, RouteMatch, Routed, SessionKeys};
use ck_data_control::{
    BoundTarget, DataControl, DataKind, DataRef, KeyRecord, Outcome, Purpose, Refused, RequestContext,
};
use ck_provider::candidate::{self, ProviderCandidate, Rules};
use ck_provider::codec::document::{Document, Value as Node};
use ck_provider::codec::event::{Direction, Identity, Kind, LocalId};
use ck_provider::codec::{self, Operation, OwnedRequest};
#[cfg(test)]
use ck_provider::codec::{BodyMode, ClientCapability, RequestIngress};
use ck_provider::exec::Caller;
use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::format::Format;
use ck_provider::registry::dynamic::{self as registry, Registry};
use ck_provider::types::{Attempt, Client, GeminiWire, NativeAttempt, NativeObservation, Request, ResponseReaders};
use ck_provider::{classify, session, usage_snapshot};
use ck_quota::Usage;
use ck_quota::upstream::{Windows, canonical_model};
use ck_stream::{Read, Reader, Store, Terminal, Writer};
use futures_util::FutureExt as _;
use tokio::sync::{oneshot, watch};

use crate::http::body_limit::Limit;
use crate::http::gojson;
use crate::http::respond;
use crate::inference::codex_alpha;
use crate::inference::dispatch::{Failure, canonical_model_raw, check_route_only, jitter};
use crate::inference::errors;
use crate::log;
use crate::runtime::config_publication::RoutingSnapshot;
use crate::runtime::state::Runtime;

use self::attempt_log::{entry_name, pick_name};

mod attempt;
mod attempt_log;
mod attempts;
mod call;
mod candidates;
mod client;
mod count_rejection;
mod credits;
mod delivery;
mod failures;
mod finalizer;
mod handlers;
mod intake;
use crate::observability::capture::projection::{AttemptFailure, Rejection};
use count_rejection::{CountRejection, Paired};
mod lease;
mod policy;
mod prompt;
mod refresh;
pub(crate) mod resume;
mod router;
mod serve;
mod streams;
pub(crate) mod warm_up;
pub(crate) mod websocket;

use crate::inference::responses_state::{self, Claim, Publication, StoredTurn, Turn};
use ck_data_control::continuation::HistoryScope;
use ck_provider::codec::provenance;
use client::Egress;
pub(crate) use client::Protocol;
pub(crate) use lease::Lease;
use lease::{Held, LeaseResult};
use tokio_util::sync::CancellationToken;

use crate::inference::videos::{self, Route as VideoRoute};

use attempt::Ask;
use attempts::{AttemptOutcome, Ran, Run, Tried, UpstreamModels};
#[cfg(test)]
use call::Uncatalogued;
use call::{Call, ChatRejection, Exchange, GatewayDispatch, NativeTerminal};
use candidates::{build_candidates, refs};
pub(crate) use delivery::retrieve_response;
use delivery::{Delivery, Uncommitted, response_egress};
use failures::{
    codec_stop, defective, ended, failed, owner_stopped, producer_lost, refused, skip, stored, uncommitted_error,
};
use finalizer::{Finalizer, Parts, Start, Wire};
pub(crate) use handlers::{
    chat_completions, deferred_chat_poll, images, responses_compact, responses_input_tokens, speech, video_create,
    video_poll,
};
pub(crate) use intake::handle;
use intake::{Input, SocketTurn, handle_input};
#[cfg(test)]
use serve::include_usage;
use serve::serve;
pub(crate) use streams::Streams;
use streams::{Upload, rebuild};

/// The old handler's `stream` and `model` peek: only `"stream": true` streams, and a model
/// that is not a string routes as the empty name.
fn local_id() -> LocalId {
    LocalId::new(&uuid::Uuid::new_v4().simple().to_string()).expect("32 ASCII digits")
}

/// A local answer after admission: its status and the response.
type Local = (u16, Response);

/// The target an attempt binds (`BoundTarget`): ck-provider's candidate and
/// the configured capability of the target's model.
type Target = BoundTarget<Arc<ProviderCandidate>, Option<ck_provider::exec::ResolvedModel>, Arc<str>>;

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;

async fn cancelled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}
