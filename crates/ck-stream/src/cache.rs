use std::{
    collections::{BTreeSet, HashMap},
    hash::{BuildHasherDefault, Hasher},
    io,
    ops::Bound::{Excluded, Unbounded},
    panic::AssertUnwindSafe,
    sync::{
        Arc, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use parking_lot::MutexGuard;

use crate::{
    Config, Error, Limits, Reader, Terminal, Writer,
    pool::Pool,
    publication::{State, Stream},
};

mod clock;
mod evict;
pub(crate) mod schedule;
use clock::checked_add;
pub use clock::{Clock, ManualClock, MonotonicClock};
use evict::Need;
use schedule::{DECAY_INTERVAL, Schedule};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Hashes stream ids by one multiplication. The store assigns ids sequentially, so no client
/// chooses the keys in the table, and a lookup skips SipHash's cost.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(self.0.rotate_left(8) ^ u64::from(byte));
        }
    }
    fn write_u64(&mut self, id: u64) {
        self.0 = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// A cached stream and its key in `order`, which removal needs: keys lag the last read.
struct Entry {
    stream: Arc<Stream>,
    queued: Duration,
    dependents: Vec<u64>,
    idle_key: Option<(Duration, u64)>,
}

#[derive(Default)]
pub(crate) struct Cache {
    streams: HashMap<u64, Entry, BuildHasherDefault<IdHasher>>,
    order: BTreeSet<(Duration, u64)>,
    /// Pressure considers whole idle exchanges. Expiry still considers individual streams.
    idle: BTreeSet<((Duration, u64), u64)>,
}

impl Cache {
    fn insert(&mut self, stream: Arc<Stream>) {
        let queued = stream.last_read();
        self.order.insert((queued, stream.id));
        if let Some(request) = stream.request() {
            self.unqueue(request.id);
            self.streams.get_mut(&request.id).unwrap().dependents.push(stream.id);
        }
        self.streams.insert(
            stream.id,
            Entry {
                stream,
                queued,
                dependents: Vec::new(),
                idle_key: None,
            },
        );
    }

    fn get(&self, id: u64) -> Option<Arc<Stream>> {
        self.streams.get(&id).map(|entry| entry.stream.clone())
    }

    fn take(&mut self, id: u64) -> Option<Entry> {
        let entry = self.streams.remove(&id)?;
        self.order.remove(&(entry.queued, id));
        if let Some(key) = entry.idle_key {
            self.idle.remove(&(key, id));
        }
        Some(entry)
    }

    /// Unlike pressure, expiry and explicit removal can leave part of a unit cached.
    fn remove(&mut self, id: u64) {
        let Some(entry) = self.take(id) else { return };
        if let Some(request) = entry.stream.request()
            && let Some(parent) = self.streams.get_mut(&request.id)
        {
            parent.dependents.retain(|&child| child != id);
            self.refresh(request.id);
        }
        // An explicitly discarded request can leave independent responses behind.
        for child in entry.dependents {
            self.refresh(child);
        }
    }

    fn requeue(&mut self, key: (Duration, u64), read: Duration) {
        self.order.remove(&key);
        self.order.insert((read, key.1));
        self.streams.get_mut(&key.1).unwrap().queued = read;
    }
}

#[repr(align(128))]
pub(crate) struct Inner {
    pub pool: Arc<Pool>,
    pub limits: Limits,
    cache: parking_lot::Mutex<Cache>,
    retention: Arc<Retention>,
    closed: AtomicBool,
    /// The first maintenance failure no caller has taken yet.
    first_error: parking_lot::Mutex<Option<io::Error>>,
    /// Runs once between planning victims and invalidating them.
    #[cfg(test)]
    evict_hook: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in a maintenance round, after any expiry and before any decay.
    #[cfg(test)]
    tick_hook: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once when a reservation asks for a frame, before it takes one.
    #[cfg(test)]
    allocate_hook: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

pub(crate) struct Retention {
    // A reader or permit can outlive the store. It still returns its charge, but cannot evict.
    owner: Weak<Inner>,
    pub(crate) metadata: AtomicUsize,
    clock: Arc<dyn Clock>,
    /// The instant at which `clock` reads zero.
    epoch: Instant,
    real_clock: bool,
    pub(crate) schedule: Arc<Schedule>,
    fence: RwLock<()>,
    active: AtomicBool,
}

impl Retention {
    pub(crate) fn refresh(&self, stream: &Stream) {
        if let Some(owner) = self.owner.upgrade() {
            let mut cache = owner.cache.lock();
            let root = stream
                .request()
                .filter(|request| cache.streams.contains_key(&request.id));
            cache.refresh(root.map_or(stream.id, |request| request.id));
        }
    }

    pub(crate) fn make_room(&self, exclude: u64, bytes: usize) -> bool {
        self.owner
            .upgrade()
            .is_some_and(|inner| inner.evict(Some(exclude), Need::Metadata(bytes)))
    }

    fn retain(&self) -> RetentionGuard<'_> {
        let lock = self.fence.write().unwrap();
        self.active.store(true, Ordering::Release);
        RetentionGuard {
            _lock: lock,
            active: &self.active,
        }
    }

    /// Lock stream state once no maintenance pass that has observed this stream is running.
    /// Reads and every writer transition that lowers a stream's reclaimable frames use this,
    /// so eviction's counted gain cannot shrink before it invalidates its victims.
    pub(crate) fn lock_stable<'a>(
        &'a self,
        stream: &'a Stream,
    ) -> (MutexGuard<'a, State>, Option<RwLockReadGuard<'a, ()>>) {
        let state = stream.state.lock();
        // Maintenance sets the flag before locking stream state. Once it has observed a
        // stream, that mutex's release/acquire edge makes later callers take the fence.
        if !self.active.load(Ordering::Acquire) {
            return (state, None);
        }
        drop(state);
        let fence = self.fence.read().unwrap();
        (stream.state.lock(), Some(fence))
    }

    pub(crate) fn reading<R>(&self, stream: &Stream, read: impl FnOnce(&mut State) -> (R, bool)) -> R {
        let (mut state, _fence) = self.lock_stable(stream);
        let (result, acquired) = read(&mut state);
        if acquired {
            stream.touch(self.clock.now());
        }
        result
    }

    pub(crate) fn instant(&self) -> Instant {
        self.epoch + self.clock.now()
    }
}

struct RetentionGuard<'a> {
    _lock: RwLockWriteGuard<'a, ()>,
    active: &'a AtomicBool,
}

impl Drop for RetentionGuard<'_> {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

impl Inner {
    fn expire(&self) -> Option<Duration> {
        let now = self.retention.clock.now();
        let _retention = self.retention.retain();
        let mut cache = self.cache.lock();
        let mut cursor = None;
        loop {
            let next = match cursor {
                None => cache.order.first(),
                Some(key) => cache.order.range((Excluded(key), Unbounded)).next(),
            };
            let &(read, id) = next?;
            if now.saturating_sub(read) <= self.limits.cache_ttl {
                return Some(read);
            }
            let stream = cache.streams[&id].stream.clone();
            let mut state = stream.state.lock();
            // An outstanding wait is a read even without publication or another poll.
            if state.readers > 0 {
                stream.touch(now);
            }
            let last_read = stream.last_read();
            if last_read != read {
                cache.requeue((read, id), last_read);
                continue;
            }
            // A held request stays while a dependent is cached, and expires on the first
            // pass after the last one leaves. A kept stream stays until its owner ends it.
            if stream.is_held() || stream.is_kept() {
                cursor = Some((read, id));
                continue;
            }
            stream.invalidate_locked(&mut state);
            drop(state);
            cache.remove(id);
        }
    }

    fn retention_deadline(&self, read: Duration) -> Option<Instant> {
        if !self.retention.real_clock {
            return Some(Instant::now() + DECAY_INTERVAL);
        }
        // `read` is a lower bound. The check must be after strict equality, even if the
        // real clock has not advanced since expire sampled it.
        let elapsed = read
            .checked_add(self.limits.cache_ttl)?
            .checked_add(Duration::from_nanos(1))?;
        self.retention.epoch.checked_add(elapsed)
    }

    fn run_tick_hook(&self) {
        #[cfg(test)]
        if let Some(hook) = self.tick_hook.lock().take() {
            hook();
        }
    }

    fn tick(&self) -> io::Result<()> {
        self.expire();
        self.run_tick_hook();
        self.pool.decay()
    }

    /// One scheduled round. A panic in expiry poisons its fence; decay holds no such
    /// fence and publishes cold ownership before punching, so a later observation can retry.
    fn maintain(&self, retain: bool, decay: bool) -> (Option<Instant>, bool) {
        let mut next = None;
        let mut phase = "expiry";
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            if retain {
                next = self.expire().and_then(|read| self.retention_deadline(read));
            }
            self.run_tick_hook();
            phase = "decay";
            if decay { self.pool.decay() } else { Ok(()) }
        }));
        let panicked = result.is_err();
        match result {
            Ok(Ok(())) => {}
            // Only decay returns an error.
            Ok(Err(error)) => {
                tracing::warn!(
                    phase,
                    kind = ?error.kind(),
                    os_error = error.raw_os_error(),
                    "stream maintenance failed"
                );
                self.record_failure(error);
            }
            // The payload stays out of the log: it can quote anything.
            Err(_) => {
                tracing::error!(phase, "stream maintenance panicked");
                self.record_failure(io::Error::other("stream maintenance tick panicked"));
            }
        }
        (next, panicked)
    }

    fn record_failure(&self, error: io::Error) {
        self.first_error.lock().get_or_insert(error);
    }

    /// Remove a stream its writer ended with `Gone`. Invalidation already freed its slot and
    /// frames, so neither eviction nor expiry would remove it before the TTL. Called after
    /// invalidation released the stream's state and the fence, so the lock order holds.
    pub(crate) fn forget(&self, stream: &Arc<Stream>) {
        // Eviction, expiry or shutdown may have removed it first.
        self.cache.lock().remove(stream.id);
    }

    /// Allocate one of the `remaining` frames a pending reservation still needs, with its
    /// first `needed` bytes populated.
    pub(crate) fn allocate(&self, exclude: u64, remaining: usize, needed: usize) -> Result<u32, Error> {
        // The hook may allocate itself, so its lock is released before it runs.
        #[cfg(test)]
        let hook = self.allocate_hook.lock().take();
        #[cfg(test)]
        if let Some(hook) = hook {
            hook();
        }
        let mut evicted_for_tmpfs = false;
        loop {
            match self.pool.allocate_run(needed, remaining) {
                Ok(frame) => return Ok(frame),
                Err(error) if error.kind() == io::ErrorKind::OutOfMemory && error.raw_os_error().is_none() => {
                    if !self.evict(Some(exclude), Need::Frames(remaining)) {
                        return Err(Error::StoreFull);
                    }
                }
                // tmpfs refused growth (ENOSPC) or a cold prefault (EFAULT). Evicted frames are
                // already backed, so retry once; a second refusal keeps the OS cause.
                Err(error)
                    if !evicted_for_tmpfs
                        && matches!(error.raw_os_error(), Some(libc::ENOSPC | libc::EFAULT))
                        && self.evict(Some(exclude), Need::ResidentFrames(remaining)) =>
                {
                    evicted_for_tmpfs = true;
                }
                Err(error) => return Err(Error::Io(error)),
            }
        }
    }
}

/// Runtime owner of retention and the maintenance thread.
/// Dropping readers or writers does not remove cached responses.
pub struct Store {
    pub(crate) inner: Arc<Inner>,
    schedule: Arc<Schedule>,
    worker: Option<JoinHandle<()>>,
}

impl Store {
    pub fn open(config: Config) -> io::Result<Self> {
        let epoch = Instant::now();
        Self::start(&config, config.resolve()?, Arc::new(MonotonicClock(epoch)), epoch, true)
    }

    /// Test a small shared budget independently of the host cgroup.
    #[cfg(feature = "testing")]
    pub fn with_metadata_budget(config: Config, total: usize) -> io::Result<Self> {
        let mut limits = config.resolve()?;
        assert!(total >= limits.max_metadata_bytes);
        limits.total_metadata_bytes = total;
        let epoch = Instant::now();
        Self::start(&config, limits, Arc::new(MonotonicClock(epoch)), epoch, true)
    }

    /// [`Writer::now`] then reads `clock` from the time of this call.
    pub fn with_clock(config: Config, clock: Arc<dyn Clock>) -> io::Result<Self> {
        let epoch = Instant::now();
        Self::start(&config, config.resolve()?, clock, epoch, false)
    }

    pub(crate) fn start(
        config: &Config,
        limits: Limits,
        clock: Arc<dyn Clock>,
        epoch: Instant,
        real_clock: bool,
    ) -> io::Result<Self> {
        let pool = Arc::new(Pool::open(
            &config.directory,
            limits.pool_frames,
            config.header_slots,
            config.workers,
            limits.startup_reserve_frames,
        )?);
        let schedule = pool.schedule.clone();
        let inner = Arc::new_cyclic(|owner| Inner {
            pool,
            limits,
            cache: parking_lot::Mutex::new(Cache::default()),
            retention: Arc::new(Retention {
                owner: owner.clone(),
                metadata: AtomicUsize::new(0),
                clock,
                epoch,
                real_clock,
                schedule: schedule.clone(),
                fence: RwLock::new(()),
                active: AtomicBool::new(false),
            }),
            closed: AtomicBool::new(false),
            first_error: parking_lot::Mutex::new(None),
            #[cfg(test)]
            evict_hook: parking_lot::Mutex::new(None),
            #[cfg(test)]
            tick_hook: parking_lot::Mutex::new(None),
            #[cfg(test)]
            allocate_hook: parking_lot::Mutex::new(None),
        });
        let weak = Arc::downgrade(&inner);
        let worker_schedule = schedule.clone();
        let worker = std::thread::Builder::new()
            .name("ck-stream-decay".into())
            .spawn(move || worker_schedule.run(weak))?;
        Ok(Self {
            inner,
            schedule,
            worker: Some(worker),
        })
    }

    pub fn limits(&self) -> Limits {
        self.inner.limits
    }
    pub fn capacity_frames(&self) -> u32 {
        self.inner.pool.capacity()
    }
    pub fn used_metadata_bytes(&self) -> usize {
        self.inner.retention.metadata.load(Ordering::Acquire)
    }
    pub fn used_frames(&self) -> u32 {
        self.inner.pool.used()
    }
    pub fn backed_frames(&self) -> u32 {
        self.inner.pool.backed_frames()
    }

    /// Admit one exclusive producer. The returned id is an internal generation, not an auth token.
    pub fn create(&self) -> Result<Writer, Error> {
        self.admit(None)
    }

    /// Admit a response stream that depends on `request`, the request stream of its exchange:
    /// the response charges the request's frame and metadata quota,
    /// and the request neither expires nor is evicted on its own while a dependent is cached.
    /// `Gone` if the request left the cache; `InvalidRecord` if `request` is itself dependent
    /// or belongs to another store.
    pub fn create_dependent(&self, request: &Writer) -> Result<Writer, Error> {
        // Another store's request has another cache lock and other limits.
        if !Arc::ptr_eq(request.store(), &self.inner) {
            return Err(Error::InvalidRecord);
        }
        let request = request.stream();
        // Charged before admission may evict another stream for a header slot.
        request.charge_dependency()?;
        let admitted = self.admit(Some(request));
        if admitted.is_err() {
            request.release_dependency();
        }
        admitted
    }

    fn admit(&self, request: Option<&Arc<Stream>>) -> Result<Writer, Error> {
        // Invalidation frees slots even while handles to an evicted exchange still exist.
        let slot = loop {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            if let Some(slot) = self.inner.pool.claim_slot() {
                break slot;
            }
            if !self.inner.evict(request.map(|request| request.id), Need::Slot) {
                return Err(Error::StoreFull);
            }
        };
        // Allocate before taking the cache lock, which every admission and lookup waits on:
        // a stream's 128-byte-aligned allocation is slow under contention.
        let mut storage = Arc::<Stream>::new_uninit();
        let mut cache = self.inner.cache.lock();
        let id = if self.inner.closed.load(Ordering::Acquire) {
            Err(Error::Closed)
        } else {
            checked_add(&NEXT_ID, 1).ok_or(Error::StorageExhausted)
        }
        // Linked under the cache lock, which eviction and expiry hold until they invalidate.
        .and_then(|id| request.map_or(Ok(id), |request| request.depend().map(|()| id)))?;
        let now = self.inner.retention.clock.now();
        Arc::get_mut(&mut storage)
            .expect("unshared allocation")
            .write(Stream::new(
                id,
                slot,
                self.inner.pool.clone(),
                self.inner.retention.clone(),
                self.inner.limits,
                now,
                request.cloned(),
            ));
        // SAFETY: the stream was written into this unshared allocation just above.
        let stream = unsafe { storage.assume_init() };
        cache.insert(stream.clone());
        self.schedule.admit();
        Ok(Writer::new(self.inner.clone(), stream))
    }

    /// Attach at the number of complete records already consumed. Authorization belongs to the caller.
    pub fn reader(&self, id: u64, after: u64) -> Result<Reader, Error> {
        let stream = self.inner.cache.lock().get(id).ok_or(Error::Gone)?;
        Reader::new(stream, after, false)
    }

    /// A [`reader`](Self::reader) that delivers the stream to a client: while it waits at the
    /// published end, [`Writer::demand`](crate::Writer::demand) asks the producer to publish
    /// the complete prefix it holds rather than wait for its batch timer.
    pub fn egress_reader(&self, id: u64, after: u64) -> Result<Reader, Error> {
        let stream = self.inner.cache.lock().get(id).ok_or(Error::Gone)?;
        Reader::new(stream, after, true)
    }

    /// Expire with the injected clock and perform one decay pass; errors remain visible.
    pub fn tick(&self) -> io::Result<()> {
        self.inner.tick()
    }

    /// The first maintenance failure since the last call; every failed round is logged.
    pub fn take_reclaim_error(&self) -> Option<io::Error> {
        self.inner.first_error.lock().take()
    }

    /// Stop admission, publish cancellation, join maintenance, then release cache retention.
    /// Existing leases retain their mapping until their own drop.
    pub fn shutdown(&mut self) -> io::Result<()> {
        self.inner.closed.store(true, Ordering::Release);
        {
            let _retention = self.inner.retention.retain();
            let cache = std::mem::take(&mut *self.inner.cache.lock());
            for Entry { stream, .. } in cache.streams.into_values() {
                stream.finish(Terminal::Shutdown);
            }
        }
        self.schedule.stop();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| io::Error::other("stream maintenance thread panicked"))?;
        }
        self.take_reclaim_error().map_or(Ok(()), Err)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // A dropped store has nowhere to report; callers that need the error call shutdown first.
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests;
