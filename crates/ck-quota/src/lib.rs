//! Control-key token balances (design §7, §8): the only owner of the quota algorithm.
//!
//! A balance belongs to a control-key record reference, never to a key value or a person.
//! Admission needs a balance above zero and no storage fault; it estimates nothing and
//! reserves nothing. Each admitted attempt gets a [`Scope`] that settles at most once with
//! the upstream's last reported usage, saturating at zero; no usage charges zero and is
//! marked unreported. Settling only touches memory: one owned background writer saves the
//! whole image through the injected [`Store`], in `spawn_blocking`, one save at a time, so
//! responses never wait for the disk. A failed save pauses admission until a retry with
//! 1 to 30 s backoff succeeds. This crate does no file I/O itself (design §4).

pub mod upstream;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

/// The saved image's format version.
pub const FORMAT: u32 = 1;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(30);

/// The whole saved image: `{"format":1,"revision":7,"records":{"demo":{"remaining":93}}}`.
/// It holds record references and balances only, no key values or identities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub format: u32,
    pub revision: u64,
    pub records: BTreeMap<String, Record>,
}

/// One control-key record's balance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub remaining: u64,
}

/// The persistence seam the assembly layer implements (with ck-utils). Both calls block and
/// run on blocking threads.
pub trait Store: Send + Sync + 'static {
    /// The last saved image; `None` when nothing was ever saved.
    fn load(&self) -> io::Result<Option<Snapshot>>;
    /// Replaces the saved image durably; an error means it may not be durable.
    fn save(&self, snapshot: &Snapshot) -> io::Result<()>;
}

/// Time for the writer's retry backoff, injectable so tests never sleep.
pub trait Clock: Send + Sync + 'static {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// Tokio's timer.
pub struct TokioClock;

impl Clock for TokioClock {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Upstream-reported token usage of one scope, as the provider normalized it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub total: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
}

/// What a settlement deducts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    /// Upstream-reported tokens.
    Reported(u64),
    /// No usage was reported: nothing is deducted, and this is not a reported zero.
    Unreported,
}

impl Charge {
    /// The reported total; else input plus output; else unreported. Never total plus parts.
    pub fn of(usage: Option<Usage>) -> Charge {
        match usage {
            Some(Usage { total: Some(total), .. }) => Charge::Reported(total),
            Some(Usage { input, output, .. }) if input.is_some() || output.is_some() => {
                Charge::Reported(input.unwrap_or(0).saturating_add(output.unwrap_or(0)))
            }
            _ => Charge::Unreported,
        }
    }

    /// Tokens deducted.
    pub fn tokens(self) -> u64 {
        match self {
            Charge::Reported(tokens) => tokens,
            Charge::Unreported => 0,
        }
    }
}

/// Why admission is refused. Status codes (design §3, 2026-11-18): `NotInitialized` 403
/// `quota_not_initialized`, `Exhausted` 429 `insufficient_quota`, `StorageUnavailable` 503
/// `quota_storage_unavailable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotInitialized,
    Exhausted,
    StorageUnavailable,
}

/// One admitted attempt's accounting scope. Observations replace each other (cumulative
/// snapshots); [`Quota::settle`] charges the last one, once.
#[derive(Debug)]
pub struct Scope {
    record: String,
    usage: Option<Usage>,
    settled: bool,
}

impl Scope {
    /// The control-key record reference.
    pub fn record(&self) -> &str {
        &self.record
    }

    /// Records the latest cumulative usage snapshot, replacing any earlier one.
    pub fn observe(&mut self, usage: Usage) {
        self.usage = Some(usage);
    }
}

/// An admitted request (slice-2 plan §5.2). Only [`Quota::admit`] checks the balance and the
/// save state; [`Admission::scope`] mints a fresh scope for every attempt of the admitted
/// request without checking either again, so a fallback attempt still runs after an earlier
/// attempt drained the balance or a save failed (design: admitted work continues). Not
/// `Clone`: one admission per request.
#[derive(Debug)]
pub struct Admission {
    record: String,
}

impl Admission {
    /// The control-key record reference.
    pub fn record(&self) -> &str {
        &self.record
    }

    /// A new, unsettled accounting scope for one attempt of this request.
    pub fn scope(&self) -> Scope {
        Scope {
            record: self.record.clone(),
            usage: None,
            settled: false,
        }
    }
}

/// A settled scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settlement {
    pub charge: Charge,
    pub remaining: u64,
    pub live_revision: u64,
}

/// Why a settlement deducted nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettleError {
    /// The scope was already settled.
    AlreadySettled,
    /// The live revision is `u64::MAX`, so the debit cannot be recorded as a new image.
    /// Nothing changed; admission stays paused and shutdown reports [`Unsaved`].
    RevisionExhausted,
}

const REVISION_EXHAUSTED: &str = "quota revision exhausted; the image cannot record another change";

/// In-memory and saved revisions: `saved` advances only after a whole save succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revisions {
    pub live: u64,
    pub saved: u64,
}

/// Shutdown could not save the latest image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsaved {
    pub revisions: Revisions,
    pub error: Option<String>,
}

/// The shared quota state. Cheap to clone.
#[derive(Clone)]
pub struct Quota {
    inner: Arc<Inner>,
}

/// The owned background writer; [`Writer::shutdown`] drains it.
pub struct Writer {
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), Unsaved>>,
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    dirty: Notify,
}

struct State {
    records: HashMap<String, u64>,
    live: u64,
    saved: u64,
    fault: Option<String>,
    /// A debit was refused because no revision was left; never cleared by a save.
    exhausted: bool,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The whole image when memory is ahead of the last successful save.
    fn pending(&self) -> Option<Snapshot> {
        let state = self.lock();
        (state.live > state.saved).then(|| state.snapshot())
    }

    /// A save of `snapshot` succeeded. Only the saved revision moves: memory may already be
    /// newer than the image and is never set back to it.
    fn saved(&self, snapshot: &Snapshot) {
        let mut state = self.lock();
        state.saved = state.saved.max(snapshot.revision);
        if state.saved >= state.live && !state.exhausted {
            state.fault = None;
        }
    }

    fn faulted(&self, error: &io::Error) {
        self.lock().fault = Some(error.to_string());
    }

    fn revisions(&self) -> Revisions {
        let state = self.lock();
        Revisions {
            live: state.live,
            saved: state.saved,
        }
    }

    fn unsaved(&self) -> Option<Unsaved> {
        let state = self.lock();
        (state.saved < state.live || state.exhausted).then(|| Unsaved {
            revisions: Revisions {
                live: state.live,
                saved: state.saved,
            },
            error: state.fault.clone(),
        })
    }
}

impl State {
    fn restore(snapshot: Option<Snapshot>) -> io::Result<State> {
        let Some(snapshot) = snapshot else {
            return Ok(State {
                records: HashMap::new(),
                live: 0,
                saved: 0,
                fault: None,
                exhausted: false,
            });
        };
        if snapshot.format != FORMAT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported quota format {}", snapshot.format),
            ));
        }
        let records = snapshot
            .records
            .into_iter()
            .map(|(record, value)| (record, value.remaining))
            .collect();
        Ok(State {
            records,
            live: snapshot.revision,
            saved: snapshot.revision,
            fault: None,
            exhausted: false,
        })
    }

    fn snapshot(&self) -> Snapshot {
        let records = self
            .records
            .iter()
            .map(|(record, &remaining)| (record.clone(), Record { remaining }))
            .collect();
        Snapshot {
            format: FORMAT,
            revision: self.live,
            records,
        }
    }
}

/// Loads the saved image (on a blocking thread) and starts the writer. A file that does not
/// load, or has another format, is an error: it never comes back as a fresh or full state.
pub async fn start(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> io::Result<(Quota, Writer)> {
    let loader = store.clone();
    let snapshot = tokio::task::spawn_blocking(move || loader.load())
        .await
        .map_err(io::Error::other)??;
    let inner = Arc::new(Inner {
        state: Mutex::new(State::restore(snapshot)?),
        dirty: Notify::new(),
    });
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(write(inner.clone(), store, clock, stopped));
    Ok((Quota { inner: inner.clone() }, Writer { stop, task, inner }))
}

/// The single writer: saves the latest whole image whenever memory is ahead, one blocking
/// save at a time; after a failure waits 1, 2, 4 ... 30 s before saving the latest image again.
async fn write(
    inner: Arc<Inner>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    mut stopped: watch::Receiver<bool>,
) -> Result<(), Unsaved> {
    // A dropped Writer counts as a stop, so the task ends once nothing is pending.
    let stopping = |stopped: &watch::Receiver<bool>| *stopped.borrow() || stopped.has_changed().is_err();
    let mut delay = FIRST_RETRY;
    loop {
        let Some(snapshot) = inner.pending() else {
            if stopping(&stopped) {
                return Ok(());
            }
            tokio::select! {
                () = inner.dirty.notified() => {}
                _ = stopped.changed() => {}
            }
            continue;
        };
        let saver = store.clone();
        // Not cancellable once started: shutdown awaits it (design §6).
        let saved = tokio::task::spawn_blocking(move || saver.save(&snapshot).map(|()| snapshot))
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
        match saved {
            Ok(snapshot) => {
                inner.saved(&snapshot);
                delay = FIRST_RETRY;
            }
            Err(error) => {
                inner.faulted(&error);
                if stopping(&stopped) {
                    return inner.unsaved().map_or(Ok(()), Err);
                }
                tokio::select! {
                    () = clock.sleep(delay) => {}
                    _ = stopped.changed() => {}
                }
                delay = (delay * 2).min(LAST_RETRY);
            }
        }
    }
}

/// Offline `quota init`: creates `record` with `tokens`, saved before returning. An existing
/// record is `AlreadyExists`; an image that does not load is never replaced.
pub fn initialize(store: &dyn Store, record: &str, tokens: u64) -> io::Result<()> {
    save_change(store, record, |current| {
        if current.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("quota record {record} already exists"),
            ));
        }
        Ok(tokens)
    })
}

/// An explicit change to an initialized offline quota record.
#[derive(Clone, Copy)]
pub enum Update {
    TopUp(u64),
    Reset(u64),
}

/// Changes an existing balance while the caller owns the store, saving before returning.
pub fn update(store: &dyn Store, record: &str, update: Update) -> io::Result<()> {
    save_change(store, record, |current| {
        let current = current.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("quota record {record} is not initialized"),
            )
        })?;
        match update {
            Update::TopUp(tokens) => current
                .checked_add(tokens)
                .ok_or_else(|| io::Error::other("quota balance exhausted; top-up would overflow")),
            Update::Reset(tokens) => Ok(tokens),
        }
    })
}

fn save_change(
    store: &dyn Store,
    record: &str,
    balance: impl FnOnce(Option<u64>) -> io::Result<u64>,
) -> io::Result<()> {
    let mut state = State::restore(store.load()?)?;
    let remaining = balance(state.records.get(record).copied())?;
    state.live = state
        .live
        .checked_add(1)
        .ok_or_else(|| io::Error::other(REVISION_EXHAUSTED))?;
    state.records.insert(record.to_owned(), remaining);
    store.save(&state.snapshot())
}

impl Quota {
    /// Early admission for an enabled control-key record. Each attempt's scope comes from
    /// [`Admission::scope`].
    pub fn admit(&self, record: &str) -> Result<Admission, Refusal> {
        let state = self.inner.lock();
        // At revision u64::MAX no debit can be recorded, so nothing is admitted to incur one.
        if state.fault.is_some() || state.live == u64::MAX {
            return Err(Refusal::StorageUnavailable);
        }
        match state.records.get(record) {
            None => Err(Refusal::NotInitialized),
            Some(0) => Err(Refusal::Exhausted),
            Some(_) => Ok(Admission {
                record: record.to_owned(),
            }),
        }
    }

    /// Deducts the scope's last observed usage from memory, once, saturating at zero, and
    /// wakes the writer. Does not wait for any save. Admission is never revoked by it.
    pub fn settle(&self, scope: &mut Scope) -> Result<Settlement, SettleError> {
        if scope.settled {
            return Err(SettleError::AlreadySettled);
        }
        let charge = Charge::of(scope.usage);
        let mut state = self.inner.lock();
        let current = state.records.get(&scope.record).copied();
        let remaining = current.map_or(0, |balance| balance.saturating_sub(charge.tokens()));
        let changed = current.is_some_and(|balance| balance != remaining);
        // The revision must advance before anything changes; at u64::MAX nothing does.
        let live = if changed {
            match state.live.checked_add(1) {
                Some(next) => next,
                None => {
                    state.exhausted = true;
                    state.fault = Some(REVISION_EXHAUSTED.to_owned());
                    return Err(SettleError::RevisionExhausted);
                }
            }
        } else {
            state.live
        };
        if let Some(balance) = state.records.get_mut(&scope.record) {
            *balance = remaining;
        }
        state.live = live;
        drop(state);
        scope.settled = true;
        if changed {
            self.inner.dirty.notify_one();
        }
        Ok(Settlement {
            charge,
            remaining,
            live_revision: live,
        })
    }

    /// The current in-memory balance.
    pub fn balance(&self, record: &str) -> Option<u64> {
        self.inner.lock().records.get(record).copied()
    }

    /// The live and saved revisions.
    pub fn revisions(&self) -> Revisions {
        self.inner.revisions()
    }

    /// The last save error while admission is paused.
    pub fn fault(&self) -> Option<String> {
        self.inner.lock().fault.clone()
    }
}

impl Writer {
    /// Stops the writer after normal work: a waiting retry is cancelled, a running save is
    /// awaited, and the latest image gets one final save. `Unsaved` when it is not durable.
    pub async fn shutdown(self) -> Result<(), Unsaved> {
        let _ = self.stop.send(true);
        let finished = self.task.await.unwrap_or_else(|error| {
            Err(Unsaved {
                revisions: self.inner.revisions(),
                error: Some(error.to_string()),
            })
        });
        finished?;
        // A debit after the writer's last save is not durable either.
        self.inner.unsaved().map_or(Ok(()), Err)
    }
}
