//! The usage counts of the client keys that have a limit: the only owner of the quota algorithm.
//!
//! A count belongs to a client key's id, never to its value or a person. [`Quota::configure`]
//! says which keys are limited; a key without a limit is neither counted nor held up by the
//! store. Admission needs a count below the limit and no storage fault; it estimates nothing
//! and reserves nothing. Each admitted attempt gets a [`Scope`], which settling consumes, with
//! the upstream's last reported usage, so requests under way may pass the limit; no usage
//! charges zero and is marked unreported. A count starts anew with its [`period`], when it is
//! read or charged. Settling only touches memory: one owned background writer saves the whole
//! image through the injected [`Store`], in `spawn_blocking`, one save at a time and a few
//! seconds apart, so responses never wait for the disk; a crash loses what was counted since
//! the last save. A failed save pauses admission until a retry with 1 to 30 s backoff
//! succeeds. This crate does no file I/O itself.

pub mod period;
pub mod upstream;

use chrono::{DateTime, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

pub use period::Reset;

/// A save rewrites the whole database behind the lock that credential refreshes wait for, so
/// the charges of this long after one go into the next together.
const SAVE_EVERY: Duration = Duration::from_secs(5);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(30);

/// The whole saved image: the count of every limited key that used anything, by key id. It
/// holds no key values or identities. A key without a record has used nothing.
pub type Image = BTreeMap<String, Record>;

/// The unit of a key's count and limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Tokens,
    NanoUsd,
}

/// What one key used in its current period.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// Configuration revision that started this count. A delayed save must not undo a reset.
    pub generation: u64,
    pub unit: Unit,
    pub used: u64,
    /// The kind of period `used` was counted in: a count is worth nothing in another.
    pub reset: Reset,
    /// The first day of that period, in the server's local time; `None` when it never ends.
    pub since: Option<NaiveDate>,
}

impl Record {
    fn new(unit: Unit, reset: Reset, today: NaiveDate, generation: u64) -> Record {
        Record {
            generation,
            unit,
            used: 0,
            reset,
            since: reset.start(today),
        }
    }

    /// Starts anew once a later period began. A clock that went back changes nothing.
    fn roll(&mut self, today: NaiveDate) {
        if self.reset.start(today) > self.since {
            *self = Record::new(self.unit, self.reset, today, self.generation);
        }
    }
}

/// The limit of one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub unit: Unit,
    pub amount: u64,
    pub reset: Reset,
}

/// Where a limited key stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Standing {
    pub unit: Unit,
    pub used: u64,
    pub limit: u64,
    /// When the count starts anew; `None` for a limit that never resets.
    pub resets_at: Option<DateTime<Utc>>,
}

impl Standing {
    pub fn reached(&self) -> bool {
        self.used >= self.limit
    }
}

/// The persistence seam the assembly layer implements. Loads and saves run on blocking threads.
pub trait Store: Send + Sync + 'static {
    /// The installed configuration revision, read from memory. Stores without configuration use one generation.
    fn generation(&self) -> u64 {
        0
    }
    /// The last saved image; empty when nothing was ever saved.
    fn load(&self) -> io::Result<Image>;
    /// Replaces the saved image durably; an error means it may not be durable.
    fn save(&self, image: &Image) -> io::Result<()>;
}

/// Time for the periods and the writer's retry backoff, injectable so tests never sleep.
pub trait Clock: Send + Sync + 'static {
    /// The date in the server's local time.
    fn today(&self) -> NaiveDate;
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// The system's clock and Tokio's timer.
pub struct TokioClock;

impl Clock for TokioClock {
    fn today(&self) -> NaiveDate {
        Local::now().date_naive()
    }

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

/// What a settlement counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    /// Upstream-reported tokens.
    Reported(u64),
    /// No usage was reported: nothing is counted, and this is not a reported zero.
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

    /// Tokens counted.
    pub fn tokens(self) -> u64 {
        match self {
            Charge::Reported(tokens) => tokens,
            Charge::Unreported => 0,
        }
    }
}

/// Why admission is refused: `Exhausted` is 429 `insufficient_quota`, `StorageUnavailable` 503
/// `quota_storage_unavailable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Exhausted(Unit),
    StorageUnavailable,
}

/// One admitted attempt's accounting scope. Observations replace each other (cumulative
/// snapshots); [`Quota::settle`] consumes the scope and charges the last one.
#[derive(Debug)]
pub struct Scope {
    record: String,
    serial: u64,
    usage: Option<Usage>,
    /// Cost of the final usage snapshot in the same units as the cost records.
    pub cost_nano_usd: u64,
}

impl Scope {
    /// The id of the client key.
    pub fn record(&self) -> &str {
        &self.record
    }

    /// Records the latest cumulative usage snapshot, replacing any earlier one.
    pub fn observe(&mut self, usage: Usage) {
        self.usage = Some(usage);
    }
}

/// An admitted request. Only [`Quota::admit`] checks the count and the
/// save state; [`Admission::scope`] mints a fresh scope for every attempt of the admitted
/// request without checking either again, so a fallback attempt still runs after an earlier
/// attempt reached the limit or a save failed: admitted work continues. Not
/// `Clone`: one admission per request.
#[derive(Debug)]
pub struct Admission {
    pub unit: Unit,
    record: String,
    serial: u64,
}

impl Admission {
    /// The id of the client key.
    pub fn record(&self) -> &str {
        &self.record
    }

    /// A new, unsettled accounting scope for one attempt of this request.
    pub fn scope(&self) -> Scope {
        Scope {
            record: self.record.clone(),
            serial: self.serial,
            usage: None,
            cost_nano_usd: 0,
        }
    }
}

/// A settled scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settlement {
    /// Tokens of the settled reports: zero when the count the attempt was admitted under is gone.
    pub charge: Charge,
    pub used: u64,
}

/// Changes in memory and in the last save, counted from the start of the process: `saved`
/// advances only after a whole save succeeds.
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
    store: std::sync::Weak<dyn Store>,
    inner: Arc<Inner>,
}

/// The owned background writer; [`Writer::shutdown`] drains it.
pub struct Writer {
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), Unsaved>>,
    inner: Arc<Inner>,
}

struct Inner {
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    dirty: Notify,
}

/// What only memory holds of a limited key.
#[derive(Clone, Copy)]
struct Counted {
    amount: u64,
    /// Which count this is: an id that lost its limit and has one again has another count,
    /// which a request admitted before must not be charged to.
    serial: u64,
}

#[derive(Default)]
struct State {
    /// The count of every limited key.
    records: BTreeMap<String, Record>,
    /// The same keys' limits.
    limits: HashMap<String, Counted>,
    /// The last serial given to a count.
    serials: u64,
    live: u64,
    saved: u64,
    fault: Option<String>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The whole image when memory is ahead of the last successful save.
    fn pending(&self) -> Option<(u64, Image)> {
        let state = self.lock();
        (state.live > state.saved).then(|| (state.live, state.image()))
    }

    /// A save of revision `saved` succeeded, so the store works again. Only the saved revision
    /// moves: memory may already be newer than the image and is never set back to it.
    fn saved(&self, saved: u64) {
        let mut state = self.lock();
        state.saved = saved;
        state.fault = None;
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
        (state.saved < state.live).then(|| Unsaved {
            revisions: Revisions {
                live: state.live,
                saved: state.saved,
            },
            error: state.fault.clone(),
        })
    }
}

impl State {
    fn image(&self) -> Image {
        (self.records.iter())
            .filter(|(_, record)| record.used > 0)
            .map(|(id, record)| (id.clone(), *record))
            .collect()
    }
}

/// Loads the saved image (on a blocking thread) and starts the writer. An image that does not
/// load is an error: it never comes back as a fresh one. No key has a limit until
/// [`Quota::configure`] names it.
pub async fn start(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> io::Result<(Quota, Writer)> {
    let loader = store.clone();
    let records = tokio::task::spawn_blocking(move || loader.load())
        .await
        .map_err(io::Error::other)??;
    let inner = Arc::new(Inner {
        clock: clock.clone(),
        state: Mutex::new(State {
            records,
            ..State::default()
        }),
        dirty: Notify::new(),
    });
    let (stop, stopped) = watch::channel(false);
    let quota = Quota {
        store: Arc::downgrade(&store),
        inner: inner.clone(),
    };
    let task = tokio::spawn(write(inner.clone(), store, clock, stopped));
    Ok((quota, Writer { stop, task, inner }))
}

/// The single writer: saves the latest whole image when memory is ahead, one blocking save at
/// a time. After a save it waits [`SAVE_EVERY`], after a failure 1, 2, 4 ... 30 s, before
/// saving the latest image again; a stop cuts either wait short.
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
        let Some((revision, image)) = inner.pending() else {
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
        // Not cancellable once started: shutdown awaits it.
        let saved = tokio::task::spawn_blocking(move || saver.save(&image))
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
        match saved {
            Ok(()) => {
                inner.saved(revision);
                delay = FIRST_RETRY;
                if !stopping(&stopped) {
                    tokio::select! {
                        () = clock.sleep(SAVE_EVERY) => {}
                        _ = stopped.changed() => {}
                    }
                }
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

impl Quota {
    /// Installs the limits in force. A key keeps its count while its limit has the same unit and
    /// period; a new limit, or one with another period, starts at zero, and the count of a key
    /// without one goes away.
    pub fn configure(&self, limits: impl IntoIterator<Item = (String, Limit)>) {
        let today = self.inner.clock.today();
        let generation = self.store.upgrade().map_or(0, |store| store.generation());
        let mut state = self.inner.lock();
        let before = state.image();
        let mut held = std::mem::take(&mut state.records);
        let known = std::mem::take(&mut state.limits);
        for (id, limit) in limits {
            // Work already admitted counts in the period it finishes in, but never in another unit.
            let held_record = held.remove(&id).filter(|record| record.unit == limit.unit);
            let serial = match held_record.and_then(|_| known.get(&id)) {
                Some(known) => known.serial,
                None => {
                    state.serials += 1;
                    state.serials
                }
            };
            let record = held_record
                .filter(|record| record.reset == limit.reset)
                .unwrap_or_else(|| Record::new(limit.unit, limit.reset, today, generation));
            state.records.insert(id.clone(), record);
            state.limits.insert(
                id,
                Counted {
                    amount: limit.amount,
                    serial,
                },
            );
        }
        if state.image() != before {
            state.live += 1;
            drop(state);
            self.inner.dirty.notify_one();
        }
    }

    /// Early admission of the client key `id`; `None` when it has no limit. Each attempt's
    /// scope comes from [`Admission::scope`].
    pub fn admit(&self, id: &str) -> Result<Option<Admission>, Refusal> {
        let Some((standing, serial)) = self.read(id) else {
            return Ok(None);
        };
        if self.fault().is_some() {
            return Err(Refusal::StorageUnavailable);
        }
        if standing.reached() {
            return Err(Refusal::Exhausted(standing.unit));
        }
        Ok(Some(Admission {
            unit: standing.unit,
            record: id.to_owned(),
            serial,
        }))
    }

    /// Adds the scope's last observed usage to the key's count in the period of now and
    /// wakes the writer. Does not wait for any save. Admission is never revoked by it. A key
    /// that lost its limit meanwhile is charged nothing, also when its id has a limit again.
    pub fn settle(&self, scope: Scope) -> Settlement {
        let charge = Charge::of(scope.usage);
        let today = self.inner.clock.today();
        let mut state = self.inner.lock();
        let same = (state.limits.get(&scope.record)).is_some_and(|counted| counted.serial == scope.serial);
        let Some(record) = state.records.get_mut(&scope.record).filter(|_| same) else {
            return Settlement {
                charge: Charge::Reported(0),
                used: 0,
            };
        };
        record.roll(today);
        let debit = match record.unit {
            Unit::Tokens => charge.tokens(),
            Unit::NanoUsd => scope.cost_nano_usd,
        };
        record.used = record.used.saturating_add(debit);
        let used = record.used;
        if debit > 0 {
            state.live += 1;
            drop(state);
            self.inner.dirty.notify_one();
        }
        Settlement { charge, used }
    }

    /// Where the key `id` stands now, from memory; `None` when it has no limit.
    pub fn standing(&self, id: &str) -> Option<Standing> {
        self.read(id).map(|(standing, _)| standing)
    }

    /// The standing of the key `id` and the serial of its count, read together.
    fn read(&self, id: &str) -> Option<(Standing, u64)> {
        let today = self.inner.clock.today();
        let mut state = self.inner.lock();
        let Counted { amount, serial } = *state.limits.get(id)?;
        let record = state.records.get_mut(id)?;
        record.roll(today);
        let Record {
            unit,
            used,
            reset,
            since,
            ..
        } = *record;
        drop(state);
        let standing = Standing {
            used,
            unit,
            limit: amount,
            resets_at: since
                .and_then(|since| reset.next(since))
                .map(|day| period::begins(&Local, day)),
        };
        Some((standing, serial))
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
        // A charge after the writer's last save is not durable either.
        self.inner.unsaved().map_or(Ok(()), Err)
    }
}
