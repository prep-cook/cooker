//! Data-control orchestration (design §5, §6, §10; slice-1-plan §3 steps 2, 3, 6, 12 and
//! 16; slice-2-plan §3, §5). It decides; it does not drive providers or own streams: the
//! application flow (ck-server `flow`) calls it in this order for one request:
//!
//! 1. The request takes one configuration [`View`] ([`DataControl::view`]); its
//!    [`View::requires_key`] and [`View::resolve`] turn a presented key value into a
//!    [`KeyRecord`] (the 401 cases stay in the access boundary, which knows headers).
//! 2. [`DataControl::admit`] claims a [`RequestId`] and runs early admission before any body
//!    byte is read: an enabled control-key record needs a balance above zero, no storage
//!    fault and an initialized record ([`Refusal`]); legacy keys are admitted as before. The
//!    admission is checked here only (slice-2-plan §5.2).
//! 3. The flow matches the route ([`select::RouteMatch`]), builds the candidates and picks
//!    one through [`DataControl::selector`] (slice-2-plan §3 R2-R4).
//! 4. [`DataControl::attempt`] binds attempt `#n` to its target and output and issues its
//!    opaque [`Completion`], whose scope the request's admission mints without a second
//!    balance or storage check.
//! 5. After the producer ended and the attempt's service-owned finalizer read the last usage
//!    snapshot, [`DataControl::complete`] settles it in memory, once, without waiting for any
//!    save, and returns the [`Outcome`] with a hold of the request. The finalizer then
//!    releases its streams (`Settled`) and drops the outcome; the request ID returns when its
//!    last holder (the request or any attempt) is gone.
//!
//! The settlement order follows 546ca49d crates/ck-server/src/inference/dispatch/attempt.rs
//! `settle_spawn` (producer end, usage read, one settlement, then release); the rest is new.
//! This crate depends on neither ck-provider nor ck-stream (design §4): streams appear only
//! as [`DataRef`]s, which the server resolves.

use std::collections::HashMap;
use std::sync::Arc;

use std::sync::{Mutex, PoisonError, RwLock};

use ck_config::{Config, UpstreamTimeouts};
use ck_quota::upstream::Upstream;
use ck_quota::{Admission, Charge, Quota, Refusal, Revisions, Scope, SettleError, Settlement, Usage};

pub mod continuation;
pub mod lcp;
mod request_id;
pub mod select;

pub use request_id::{IdsExhausted, RequestHold, RequestId, RequestIds};

/// The data-control state shared by every request. Cheap to share behind an `Arc`.
pub struct DataControl {
    /// The installed configuration view; [`DataControl::configure`] replaces it and every
    /// request keeps the one it took (design §11).
    view: RwLock<Arc<View>>,
    quota: Quota,
    ids: RequestIds,
    selector: select::Selector,
    pools: Mutex<HashMap<String, usize>>,
}

/// One immutable configuration version: the config and the key map built from its
/// `access` lists. A request resolves its key and reads its config from the view it took,
/// so a later [`DataControl::configure`] never changes a request already running.
pub struct View {
    config: Arc<Config>,
    keys: HashMap<Box<[u8]>, Slot>,
}

#[derive(Clone, Copy)]
enum Slot {
    Legacy,
    /// Index into `access.control-keys`.
    Control(usize),
}

/// The data-control record a presented key selects. A key is a record, not an identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRecord<'a> {
    /// No key list is configured: anyone may call, without quota.
    Open,
    /// An `access.api-keys` key: original admission, no quota.
    Legacy,
    /// An `access.control-keys` key, by its record reference.
    Control(&'a str),
}

/// Why a request was refused before any body byte was read.
#[derive(Debug)]
pub enum Refused {
    /// No request ID is free.
    Busy(IdsExhausted),
    /// Quota admission refused the control-key record. The request's hold is kept so the
    /// refusal can be logged under its ID; dropping it returns the ID.
    Quota { request: RequestHold, reason: Refusal },
}

/// An admitted request (slice-2-plan §5 `RequestContext`).
#[derive(Debug)]
pub struct RequestContext {
    request: RequestHold,
    /// The early admission of a control-key record: every attempt mints its own scope from
    /// it without a second balance or storage check (slice-2-plan §5.2).
    admission: Option<Admission>,
    /// The client request body, once its stream exists. The session and LCP keys the
    /// attempts select with are the request's [`select::Routed`].
    pub input: Option<DataRef>,
}

/// What a [`DataRef`] points at (design §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataKind {
    Document,
    Media,
    LiveSessionMetadata,
}

/// Why a [`DataRef`] exists (design §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The client request.
    Input,
    History,
    /// One attempt's response.
    AttemptOutput,
}

/// A reference to request or response data that only the data layer resolves (design §5,
/// slice-2-plan §5 and D6): control produces and passes these; ck-server, which owns the
/// stream store, resolves them into stream handles for ck-provider. No page or frame offset
/// appears here.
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

/// A selected target (design §5 `BoundTarget`): the candidate, the upstream model this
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

/// A bound attempt (design §5 `AttemptContext`).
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
    /// The request's hold, released when this outcome drops (after logging).
    pub request: RequestHold,
    /// The control-key record reference; `None` for legacy and open access.
    pub record: Option<String>,
    /// What the last usage snapshot charges (design §7). Only control-key records deduct it.
    pub charge: Charge,
    /// The in-memory settlement of a control-key record; `None` when nothing has quota.
    pub settlement: Option<Result<Settlement, SettleError>>,
    /// The quota revisions right after settling; the saved one may lag (design §8).
    pub revisions: Revisions,
}

impl View {
    fn new(config: Arc<Config>) -> View {
        let access = config.access();
        let mut keys = HashMap::with_capacity(access.api_keys.len() + access.control_keys.len());
        for key in &access.api_keys {
            keys.insert(key.as_bytes().into(), Slot::Legacy);
        }
        // ck-config refuses a key value in both lists, so nothing is overwritten here.
        for (index, key) in access.control_keys.iter().enumerate() {
            keys.insert(key.key.as_bytes().into(), Slot::Control(index));
        }
        View { config, keys }
    }

    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    /// Whether a key must be presented: false only when both key lists are empty.
    pub fn requires_key(&self) -> bool {
        !self.config.open_access()
    }

    /// The record a presented key value selects; `None` for an unknown value. With
    /// [`View::requires_key`] false every caller is [`KeyRecord::Open`].
    pub fn resolve(&self, value: &[u8]) -> Option<KeyRecord<'_>> {
        if !self.requires_key() {
            return Some(KeyRecord::Open);
        }
        Some(match *self.keys.get(value)? {
            Slot::Legacy => KeyRecord::Legacy,
            Slot::Control(index) => KeyRecord::Control(&self.config.control_keys[index].reference),
        })
    }
}

impl DataControl {
    pub fn new(config: Arc<Config>, quota: Quota, ids: RequestIds) -> DataControl {
        let upstream = Arc::new(Upstream::new(
            select::cooling_rules(config.routing()),
            fastrand::Rng::new(),
        ));
        let selector = select::Selector::new(config.routing().clone(), upstream);
        DataControl {
            view: RwLock::new(Arc::new(View::new(config))),
            quota,
            ids,
            selector,
            pools: Mutex::new(HashMap::new()),
        }
    }

    /// The configuration version a request is served from, whole (design §11).
    pub fn view(&self) -> Arc<View> {
        self.view.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Installs a published configuration (old `install_config_and_policy`'s config swap and
    /// `publish_policy`, 546ca49d runtime/state.rs:419-424, 562-573): the key map is rebuilt
    /// from its `access` lists, and the selector and upstream state take its `routing` as the
    /// installed one. Requests already running keep the view they took, select and record
    /// their results under that view's `routing`, and keep their admission: a control key
    /// the new view no longer lists still settles its in-flight attempts to its own quota
    /// record, and a ref the new view lists without a quota record is refused at admission
    /// like any uninitialized record. The quota state is not touched.
    pub fn configure(&self, config: Arc<Config>) {
        let view = Arc::new(View::new(config));
        let mut current = self.view.write().unwrap_or_else(PoisonError::into_inner);
        self.selector
            .upstream()
            .set_rules(select::cooling_rules(view.config.routing()));
        self.selector.configure(view.config.routing().clone());
        *current = view;
    }

    /// Claims the request ID, then early admission (design §6): before the body is read.
    pub fn admit(&self, key: KeyRecord<'_>) -> Result<RequestContext, Refused> {
        let request = self.ids.claim().map_err(Refused::Busy)?;
        let admission = match key {
            KeyRecord::Open | KeyRecord::Legacy => None,
            KeyRecord::Control(record) => match self.quota.admit(record) {
                Ok(admission) => Some(admission),
                Err(reason) => return Err(Refused::Quota { request, reason }),
            },
        };
        Ok(RequestContext {
            request,
            admission,
            input: None,
        })
    }

    /// The selection state: session and LCP bindings over ck-quota's upstream state.
    pub fn selector(&self) -> &select::Selector {
        &self.selector
    }

    /// Binds attempt `number` of an admitted request to `target` and `output`, with a fresh
    /// [`Completion`] whose scope the request's admission mints: neither the balance nor the
    /// storage state is checked again, so a fallback still runs after an earlier attempt
    /// drained the balance or a save failed (slice-2-plan §5.2).
    pub fn attempt<T>(&self, request: &RequestContext, number: u32, target: T, output: DataRef) -> Attempt<T> {
        self.attempt_under(request, request, number, target, output)
    }

    /// Claims a private execution identity without admitting another client request.
    pub fn private_exchange(&self) -> Result<RequestContext, IdsExhausted> {
        Ok(RequestContext {
            request: self.ids.claim()?,
            admission: None,
            input: None,
        })
    }

    /// Binds execution to one identity and explicitly derives debit authority from the admission.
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

    /// Old `next_pool_offset` (546ca49d crates/ck-server/src/runtime/state.rs:480-497,
    /// unchanged but for the lock): the rotation of an alias pool, once per selection.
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
    /// reported none. Memory only: it never waits for the quota file (design §6, §8), so the
    /// client's completion gate may open as soon as it returns.
    pub fn complete(&self, completion: Completion, usage: Option<Usage>) -> Outcome {
        let Completion { request, scope } = completion;
        let (record, charge, settlement) = match scope {
            None => (None, Charge::of(usage), None),
            Some(mut scope) => {
                if let Some(usage) = usage {
                    scope.observe(usage);
                }
                let settlement = self.quota.settle(&mut scope);
                let charge = settlement.map_or_else(|_| Charge::of(usage), |s| s.charge);
                (Some(scope.record().to_owned()), charge, Some(settlement))
            }
        };
        Outcome {
            request,
            record,
            charge,
            settlement,
            revisions: self.quota.revisions(),
        }
    }

    /// The quota state, for balances and revisions in logs and tests.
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

    /// The control-key record reference; `None` for legacy and open access.
    pub fn record(&self) -> Option<&str> {
        self.admission.as_ref().map(Admission::record)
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
