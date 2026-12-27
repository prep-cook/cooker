//! Data-control orchestration. It decides; it does not drive providers or own streams: the
//! application flow (ck-server `flow`) calls it in this order for one request:
//!
//! 1. The request takes one configuration [`View`] ([`DataControl::view`]); its
//!    [`View::requires_key`] and [`View::resolve`] turn a presented key value into a
//!    [`KeyRecord`] (the 401 cases stay in the access boundary, which knows headers).
//! 2. [`DataControl::admit`] claims a [`RequestId`] and runs early admission before any body
//!    byte is read: a client key with a limit needs a count below it and no storage fault
//!    ([`Refusal`]), and one with a request limit a free place ([`Full`]), which the request's
//!    holders keep until they [leave](RequestHold::leave) it; any other is admitted. The
//!    admission is checked here only.
//! 3. The flow matches the route ([`select::RouteMatch`]), builds the candidates and picks
//!    one through [`DataControl::selector`].
//! 4. [`DataControl::attempt`] binds attempt `#n` to its target and output and issues its
//!    opaque [`Completion`], whose scope the request's admission mints without a second
//!    limit or storage check.
//! 5. After the producer ended and the attempt's service-owned finalizer read the last usage
//!    snapshot, [`DataControl::complete`] settles it in memory, once, without waiting for any
//!    save, and returns the [`Outcome`] with a hold of the request. The finalizer then
//!    releases its streams (`Settled`) and drops the outcome; the request ID returns when its
//!    last holder (the request or any attempt) is gone.
//!
//! The settlement order is: producer end, usage read, one settlement, then release.
//! This crate depends on neither ck-provider nor ck-stream: streams appear only
//! as [`DataRef`]s, which the server resolves.

use std::collections::HashMap;
use std::sync::Arc;

use std::sync::{Mutex, PoisonError, RwLock};
use std::time::Instant;

use chrono::{DateTime, Utc};
use ck_config::{ClientKey, Config, UpstreamTimeouts};
use ck_quota::upstream::Upstream;
use ck_quota::{Admission, AlreadySettled, Charge, Limit, Quota, Refusal, Reset, Revisions, Scope, Settlement, Usage};

pub mod continuation;
pub mod lcp;
mod places;
mod request_id;
pub mod select;

pub use places::{Full, allowed};
pub use request_id::{IdsExhausted, RequestHold, RequestId, RequestIds};

/// The data-control state shared by every request. Cheap to share behind an `Arc`.
pub struct DataControl {
    /// The installed configuration view; [`DataControl::configure`] replaces it and every
    /// request keeps the one it took.
    view: RwLock<Arc<View>>,
    quota: Quota,
    places: places::Places,
    ids: RequestIds,
    selector: select::Selector,
    pools: Mutex<HashMap<String, usize>>,
}

/// One immutable configuration version: the config and the key map built from its
/// `access.api-keys`. A request resolves its key and reads its config from the view it took,
/// so a later [`DataControl::configure`] never changes a request already running.
pub struct View {
    config: Arc<Config>,
    /// Indexes into the config's client keys, by key value.
    keys: HashMap<Box<[u8]>, usize>,
}

/// The data-control record a presented key selects. A key is a record, not an identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRecord<'a> {
    /// No client key is configured: anyone may call.
    Open,
    /// A client key, by the id of its resource.
    Key(&'a str),
}

impl<'a> KeyRecord<'a> {
    /// The id of the client key; `None` for open access.
    pub fn id(self) -> Option<&'a str> {
        match self {
            KeyRecord::Open => None,
            KeyRecord::Key(id) => Some(id),
        }
    }
}

/// Why a presented key value opens nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    Unknown,
    Disabled,
    Expired,
}

/// Why a request was refused before any body byte was read.
#[derive(Debug)]
pub enum Refused {
    /// No request ID is free.
    Busy(IdsExhausted),
    /// Quota admission refused the client key. The request's hold is kept so the
    /// refusal can be logged under its ID; dropping it returns the ID.
    Quota { request: RequestHold, reason: Refusal },
    /// The client key may not begin another request now.
    Full(Full),
}

/// An admitted request.
#[derive(Debug)]
pub struct RequestContext {
    request: RequestHold,
    /// The id of the client key; `None` for open access.
    key: Option<String>,
    /// The early admission of a key with a limit: every attempt mints its own scope from it
    /// without a second limit or storage check.
    admission: Option<Admission>,
    /// The client request body, once its stream exists. The session and LCP keys the
    /// attempts select with are the request's [`select::Routed`].
    pub input: Option<DataRef>,
}

/// What a [`DataRef`] points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataKind {
    Document,
    Media,
    LiveSessionMetadata,
}

/// Why a [`DataRef`] exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The client request.
    Input,
    History,
    /// One attempt's response.
    AttemptOutput,
}

/// A reference to request or response data that only the data layer resolves: control
/// produces and passes these; ck-server, which owns the stream store, resolves them into
/// stream handles for ck-provider. No page or frame offset appears here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataRef {
    pub kind: DataKind,
    pub purpose: Purpose,
    /// Opaque to control: the data layer's handle (the stream's id).
    pub source: u64,
    /// The logical start: records after this sequence number (0 is the beginning).
    pub after: u64,
    /// The store's own generation guard for `source`, not replaced here.
    pub generation: u64,
}

/// A selected target: the candidate, the upstream model this
/// attempt sends (from `execution_models`, possibly an alias pool's), the execution-state key
/// its cooldown is read and written under, the selection's stamps, and the target's
/// capability as configured. `C` and `S` are ck-provider's candidate and capability types.
#[derive(Debug, Clone)]
pub struct BoundTarget<C, S, M = String> {
    pub candidate: C,
    pub upstream_model: M,
    pub state_model: String,
    pub picked: select::Picked,
    pub capability: S,
}

/// A bound attempt.
#[derive(Debug)]
pub struct Attempt<T> {
    /// A further holder of the request's ID: the request ID returns only after the last
    /// attempt's finalizer released it.
    pub request: RequestHold,
    /// From 1, one more per upstream send of the request.
    pub number: u32,
    pub target: T,
    /// This attempt's response.
    pub output: DataRef,
    /// Handed to [`DataControl::complete`] once, by the attempt's service-owned finalizer.
    pub completion: Completion,
}

/// The opaque token of one attempt's settlement: whoever holds it settles that attempt, once.
#[must_use = "an attempt settles only through DataControl::complete"]
pub struct Completion {
    request: RequestHold,
    scope: Option<Scope>,
}

/// A settled attempt.
#[derive(Debug)]
pub struct Outcome {
    /// The request's hold without its place, released when this outcome drops (after logging).
    pub request: RequestHold,
    /// What the last usage snapshot charges. Only a key with a limit counts it.
    pub charge: Charge,
    /// The in-memory settlement of a key with a limit; `None` without one.
    pub settlement: Option<Result<Settlement, AlreadySettled>>,
    /// The quota revisions right after settling; the saved one may lag.
    pub revisions: Revisions,
}

impl View {
    fn new(config: Arc<Config>) -> View {
        let keys = (config.client_keys.iter().enumerate())
            .map(|(index, key)| (key.key.as_bytes().into(), index))
            .collect();
        View { config, keys }
    }

    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    /// Whether a key must be presented: false only when no client key is configured.
    pub fn requires_key(&self) -> bool {
        !self.config.open_access()
    }

    /// The record a presented key value opens now. With [`View::requires_key`] false every
    /// caller is [`KeyRecord::Open`]; a key that is off or past its time never is.
    pub fn resolve(&self, value: &[u8]) -> Result<KeyRecord<'_>, Denied> {
        self.resolve_at(value, Utc::now())
    }

    fn resolve_at(&self, value: &[u8], now: DateTime<Utc>) -> Result<KeyRecord<'_>, Denied> {
        if !self.requires_key() {
            return Ok(KeyRecord::Open);
        }
        let key = self.key(value).ok_or(Denied::Unknown)?;
        match denied(key, now) {
            Some(denied) => Err(denied),
            None => Ok(KeyRecord::Key(&key.id)),
        }
    }

    /// The patterns of the models the client key with this value may ask for; `None` when it may
    /// ask for any.
    pub fn models(&self, value: &[u8]) -> Option<&[String]> {
        self.key(value)?.models.as_deref()
    }

    /// The client key with this value, whether or not it opens anything.
    pub fn key(&self, value: &[u8]) -> Option<&ClientKey> {
        Some(&self.config.client_keys[*self.keys.get(value)?])
    }
}

/// Why `key` opens nothing at `now`: `Disabled` before `Expired`, from the instant of its
/// expiry on.
pub fn denied(key: &ClientKey, now: DateTime<Utc>) -> Option<Denied> {
    if key.disabled {
        return Some(Denied::Disabled);
    }
    key.expires_at.is_some_and(|at| at <= now).then_some(Denied::Expired)
}

/// What the ledger holds the client keys of `config` to.
fn limits(config: &Config) -> impl Iterator<Item = (String, Limit)> + '_ {
    config.client_keys.iter().filter_map(|key| {
        let limit = key.limit?;
        let reset = match limit.reset {
            ck_config::Reset::Never => Reset::Never,
            ck_config::Reset::Day => Reset::Day,
            ck_config::Reset::Week => Reset::Week,
            ck_config::Reset::Month => Reset::Month,
        };
        let tokens = limit.tokens;
        Some((key.id.clone(), Limit { tokens, reset }))
    })
}

impl DataControl {
    pub fn new(config: Arc<Config>, quota: Quota, ids: RequestIds) -> DataControl {
        let upstream = Arc::new(Upstream::new(
            select::cooling_rules(config.routing()),
            fastrand::Rng::new(),
        ));
        let selector = select::Selector::new(config.routing().clone(), upstream);
        quota.configure(limits(&config));
        let places = places::Places::default();
        places.configure(&config);
        DataControl {
            view: RwLock::new(Arc::new(View::new(config))),
            quota,
            places,
            ids,
            selector,
            pools: Mutex::new(HashMap::new()),
        }
    }

    /// The configuration version a request is served from, whole.
    pub fn view(&self) -> Arc<View> {
        self.view.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Installs a published configuration: the key map is rebuilt from its client keys, the
    /// ledger and the places take their limits, and the selector and upstream state take its
    /// `routing` as the installed one. Requests already running keep the view they took, select
    /// and record their results under that view's `routing`, and keep their admission.
    pub fn configure(&self, config: Arc<Config>) {
        let view = Arc::new(View::new(config));
        let mut current = self.view.write().unwrap_or_else(PoisonError::into_inner);
        self.selector
            .upstream()
            .set_rules(select::cooling_rules(view.config.routing()));
        self.selector.configure(view.config.routing().clone());
        self.quota.configure(limits(&view.config));
        self.places.configure(&view.config);
        *current = view;
    }

    /// Claims the request ID, then early admission: before the body is read.
    pub fn admit(&self, key: KeyRecord<'_>) -> Result<RequestContext, Refused> {
        self.admit_with(key, |places, id| places.take(id, Instant::now()))
    }

    /// [`DataControl::admit`] for a token count, a poll or a call's control: it takes no place of
    /// its key.
    pub fn admit_uncounted(&self, key: KeyRecord<'_>) -> Result<RequestContext, Refused> {
        self.admit_with(key, |_, _| Ok(None))
    }

    /// [`DataControl::admit`] for a request within an open session, which holds the place: it
    /// only counts towards the minute of its key.
    pub fn admit_within(&self, key: KeyRecord<'_>) -> Result<RequestContext, Refused> {
        self.admit_with(key, |places, id| places.count(id, Instant::now()).map(|()| None))
    }

    /// `take` takes what the request needs of the places of its key.
    fn admit_with(
        &self,
        key: KeyRecord<'_>,
        take: impl FnOnce(&places::Places, &str) -> Result<Option<places::Place>, Full>,
    ) -> Result<RequestContext, Refused> {
        let request = self.ids.claim().map_err(Refused::Busy)?;
        let admission = match key.id().map(|id| self.quota.admit(id)).transpose() {
            Ok(admission) => admission.flatten(),
            Err(reason) => return Err(Refused::Quota { request, reason }),
        };
        let place = match key.id() {
            Some(id) => take(&self.places, id).map_err(Refused::Full)?,
            None => None,
        };
        Ok(RequestContext {
            request: request.with_place(place),
            key: key.id().map(str::to_owned),
            admission,
            input: None,
        })
    }

    /// The selection state: session and LCP bindings over ck-quota's upstream state.
    pub fn selector(&self) -> &select::Selector {
        &self.selector
    }

    /// Binds attempt `number` of an admitted request to `target` and `output`, with a fresh
    /// [`Completion`] whose scope the request's admission mints: neither the limit nor the
    /// storage state is checked again, so a fallback still runs after an earlier attempt
    /// reached the limit or a save failed.
    pub fn attempt<T>(&self, request: &RequestContext, number: u32, target: T, output: DataRef) -> Attempt<T> {
        self.attempt_under(request, request, number, target, output)
    }

    /// Claims a private execution identity without admitting another client request.
    pub fn private_exchange(&self) -> Result<RequestContext, IdsExhausted> {
        Ok(RequestContext {
            request: self.ids.claim()?,
            key: None,
            admission: None,
            input: None,
        })
    }

    /// Binds execution to one identity and explicitly derives what is charged from the admission.
    pub fn attempt_under<T>(
        &self,
        execution: &RequestContext,
        admitted: &RequestContext,
        number: u32,
        target: T,
        output: DataRef,
    ) -> Attempt<T> {
        Attempt {
            request: execution.request.clone(),
            number,
            target,
            output,
            completion: Completion {
                request: execution.request.clone(),
                scope: admitted.admission.as_ref().map(Admission::scope),
            },
        }
    }

    /// Old `next_pool_offset`: the rotation of an alias pool, once per selection.
    pub fn next_pool_offset(&self, key: &str, size: usize) -> usize {
        if size <= 1 || key.trim().is_empty() {
            return 0;
        }
        let key = key.trim();
        let mut offsets = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        // ponytail: Go never prunes, so keys of removed credentials would accumulate
        // forever. Past 4096 keys the map is cleared, which restarts rotation for every
        // pool from offset 0. Upgrade path: drop a pool's key when its credential set
        // changes in reconcile.
        if offsets.len() >= 4096 && !offsets.contains_key(key) {
            offsets.clear();
        }
        let slot = offsets.entry(key.to_owned()).or_default();
        let offset = if *slot >= 2_147_483_640 { 0 } else { *slot };
        *slot = offset + 1;
        offset % size
    }

    /// The attempt deadlines (`requests.upstream-timeouts`) of the current view.
    pub fn timeouts(&self) -> UpstreamTimeouts {
        self.view().config.upstream_timeouts()
    }

    /// Settles an attempt with the last cumulative usage snapshot, `None` when the upstream
    /// reported none. Memory only: it never waits for the store, so the
    /// client's completion gate may open as soon as it returns.
    pub fn complete(&self, completion: Completion, usage: Option<Usage>) -> Outcome {
        let Completion { mut request, scope } = completion;
        request.leave();
        let settlement = scope.map(|mut scope| {
            if let Some(usage) = usage {
                scope.observe(usage);
            }
            self.quota.settle(&mut scope)
        });
        Outcome {
            request,
            charge: Charge::of(usage),
            settlement,
            revisions: self.quota.revisions(),
        }
    }

    /// The quota state, for counts and revisions.
    pub fn quota(&self) -> &Quota {
        &self.quota
    }

    /// The request-ID pool, for its live count.
    pub fn request_ids(&self) -> &RequestIds {
        &self.ids
    }

    /// The current view's configuration.
    pub fn config(&self) -> Arc<Config> {
        self.view().config.clone()
    }
}

impl RequestContext {
    pub fn id(&self) -> RequestId {
        self.request.id()
    }

    pub fn request(&self) -> &RequestHold {
        &self.request
    }

    /// The id of the client key; `None` for open access.
    pub fn record(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// The request was refused after its admission: it does not count towards the minute of its
    /// key. Its other place is free once the request is dropped.
    pub fn withdraw(&self) {
        self.request.withdraw();
    }

    /// Whether what the request uses counts towards a limit.
    pub fn limited(&self) -> bool {
        self.admission.is_some()
    }
}

impl std::fmt::Debug for Completion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Completion")
            .field("request", &self.request.id())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
