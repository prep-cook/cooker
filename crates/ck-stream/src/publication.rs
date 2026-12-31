use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use tokio::sync::OwnedSemaphorePermit;

use crate::{Error, FRAME_BYTES, Limits, Position, Record, Terminal, cache::Retention, pool::Pool};

mod final_room;
mod metadata;
mod reader;
mod scratch;
mod wakeup;
mod writer;
use final_room::FinalRoom;
use metadata::{ChargeError, reserve_metadata};
use reader::Pinned;
pub use reader::{Lease, Read, Reader};
pub use scratch::{MetadataPermit, ScratchLease, ScratchReservation};
use wakeup::Wakeup;
pub use writer::{Reservation, Writer};

const DECODER_METADATA_BYTES: usize = 8 << 20;
pub(crate) const READER_BYTES: usize = std::mem::size_of::<Reader>();
/// A stream's reference to a pool frame; readers' leases hold their own references.
pub(crate) struct Frame {
    pool: Option<u32>,
}

/// A run of consecutive records of one length, kind and correlation, laid end to end.
#[derive(Clone, Copy)]
pub(crate) struct Index {
    start: u64,
    sequence: u64,
    next_sequence: u64,
    len: u64,
    kind: u32,
    correlation: u32,
}

impl Index {
    fn extends(&self, next: &Self) -> bool {
        self.next_sequence == next.sequence
            && self.len == next.len
            && self.kind == next.kind
            && self.correlation == next.correlation
            && (self.next_sequence - self.sequence)
                .checked_mul(self.len)
                .and_then(|offset| self.start.checked_add(offset))
                == Some(next.start)
    }

    fn record(self, generation: u64, sequence: u64) -> Option<Record> {
        if !(self.sequence..self.next_sequence).contains(&sequence) {
            return None;
        }
        let start = (sequence - self.sequence)
            .checked_mul(self.len)?
            .checked_add(self.start)?;
        let end = start.checked_add(self.len)?;
        Some(Record {
            sequence,
            start: Position::at(generation, start),
            end: Position::at(generation, end),
            kind: self.kind,
            correlation: self.correlation,
        })
    }
}

pub(crate) struct State {
    frames: VecDeque<Frame>,
    base_frame: u64,
    records: VecDeque<Index>,
    base_sequence: u64,
    next_sequence: u64,
    end: u64,
    terminal: Option<Terminal>,
    pub(crate) readers: usize,
    scratch_frames: usize,
    /// The scratch frame small leases pack into, and its first unleased byte. Only leases
    /// reference it; the lease drop that frees it clears this under the same lock.
    scratch_open: Option<(u32, usize)>,
    external_metadata: usize,
    expansion: Option<metadata::Expansion>,
    // Dropped at invalidation, so an evicted stream frees its slot before its last handle drops.
    slot: Option<OwnedSemaphorePermit>,
    /// Whether this dependent stream still holds its request (`Stream::request`); released
    /// when it is invalidated or dropped.
    holding: bool,
    /// Room for the producer's final record (`Writer::reserve_final`). While it is held, a
    /// failed charge does not end the stream; any terminal frees the room.
    final_room: Option<FinalRoom>,
    /// The next record is the final one and goes into `final_room` (`Writer::release_final`).
    final_next: bool,
}

impl State {
    fn empty() -> Self {
        Self {
            frames: VecDeque::new(),
            base_frame: 0,
            records: VecDeque::new(),
            base_sequence: 0,
            next_sequence: 0,
            end: 0,
            terminal: None,
            readers: 0,
            scratch_frames: 0,
            scratch_open: None,
            external_metadata: 0,
            expansion: None,
            slot: None,
            holding: false,
            final_room: None,
            final_next: false,
        }
    }

    pub(crate) fn idle(&self) -> bool {
        self.terminal.is_some() && self.readers == 0 && self.slot.is_some()
    }

    /// Header slots that invalidation would return now.
    pub(crate) fn slot_count(&self) -> usize {
        usize::from(self.slot.is_some())
    }

    /// Readers and permits keep their own charges after invalidation.
    pub(crate) fn reclaimable_metadata(&self) -> usize {
        Stream::tables(self)
            + usize::from(self.holding) * DEPENDENCY_BYTES
            + self
                .final_room
                .as_ref()
                .map_or(0, |room| final_room::final_metadata(room.frames.len()))
    }
}

/// Bytes the dependency link charges to the exchange's metadata quota.
const DEPENDENCY_BYTES: usize = std::mem::size_of::<Arc<Stream>>();

/// Frames and metadata bytes charged to one exchange: a request stream and the response streams
/// that depend on it (`Store::create_dependent`) share the stream ceilings. A charge
/// checks and adds in one step, so concurrent handles never pass the ceiling together.
#[derive(Default)]
pub(crate) struct Quota {
    frames: AtomicUsize,
    metadata: AtomicUsize,
}

fn charge(used: &AtomicUsize, amount: usize, limit: usize) -> Result<(), Error> {
    if amount == 0 {
        return Ok(());
    }
    let mut current = used.load(Ordering::Acquire);
    loop {
        let total = current
            .checked_add(amount)
            .filter(|&total| total <= limit)
            .ok_or(Error::StorageExhausted)?;
        match used.compare_exchange_weak(current, total, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(actual) => current = actual,
        }
    }
}

#[repr(align(128))]
pub(crate) struct Stream {
    pub id: u64,
    pool: Arc<Pool>,
    retention: Arc<Retention>,
    limits: Limits,
    pub state: Mutex<State>,
    invalidated: AtomicBool,
    /// Neither evicted nor expired; `Writer::finish(Gone)` removes it (`Writer::keep_cached`).
    kept: AtomicBool,
    /// Published under the state lock so refreshing a unit never waits on its writers.
    idle: AtomicBool,
    /// Clock milliseconds of the last read.
    last_read: AtomicU64,
    /// Frames the stream gave up while leases still pin them; they still count as live.
    detached: AtomicU64,
    notify: Wakeup,
    stopped: Wakeup,
    /// Client egress readers waiting at the published end, and how many such waits began.
    /// Only these readers ask the producer to publish what it holds early (`Writer::demand`).
    egress_waiting: AtomicUsize,
    egress_waits: AtomicU64,
    demand: tokio::sync::Notify,
    /// Dependent streams holding this one: while nonzero it neither expires nor is evicted
    /// on its own; evicting its last holders frees it with them.
    held: AtomicUsize,
    /// The request stream this response stream depends on; it charges that stream's quota.
    request: Option<Arc<Stream>>,
    quota: Quota,
    /// A single record's decoding workspace, independent of the shared metadata pool.
    decoding: AtomicUsize,
}

impl Stream {
    pub(crate) fn new(
        id: u64,
        slot: OwnedSemaphorePermit,
        pool: Arc<Pool>,
        retention: Arc<Retention>,
        limits: Limits,
        now: Duration,
        request: Option<Arc<Stream>>,
    ) -> Self {
        Self {
            id,
            pool,
            retention,
            limits,
            notify: Wakeup::new(),
            stopped: Wakeup::new(),
            egress_waiting: AtomicUsize::new(0),
            egress_waits: AtomicU64::new(0),
            demand: tokio::sync::Notify::new(),
            invalidated: AtomicBool::new(false),
            kept: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            last_read: AtomicU64::new(millis(now)),
            detached: AtomicU64::new(0),
            held: AtomicUsize::new(0),
            quota: Quota::default(),
            decoding: AtomicUsize::new(0),
            state: Mutex::new(State {
                slot: Some(slot),
                holding: request.is_some(),
                ..State::empty()
            }),
            request,
        }
    }

    pub(crate) fn is_invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.idle.load(Ordering::Acquire)
    }

    pub(crate) fn is_kept(&self) -> bool {
        self.kept.load(Ordering::Acquire)
    }

    /// Whether a dependent stream holds this one.
    pub(crate) fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire) > 0
    }

    pub(crate) fn request(&self) -> Option<&Arc<Stream>> {
        self.request.as_ref()
    }

    /// Charge the link of a new dependent to this stream's quota.
    pub(crate) fn charge_dependency(&self) -> Result<(), Error> {
        if self.request.is_some() {
            // A request never depends on a stream, so dependencies form no chain or cycle.
            return Err(Error::InvalidRecord);
        }
        self.charge_metadata(DEPENDENCY_BYTES)
    }

    /// Return the link charge of a dependent whose admission failed.
    pub(crate) fn release_dependency(&self) {
        self.release_metadata(DEPENDENCY_BYTES);
    }

    /// The cache lock excludes expiry and eviction. A concurrent explicit discard
    /// after this check removes the link under that same lock.
    pub(crate) fn depend(&self) -> Result<(), Error> {
        if self.is_invalidated() {
            return Err(Error::Gone);
        }
        self.held.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn quota(&self) -> &Quota {
        self.request.as_ref().map_or(&self.quota, |request| &request.quota)
    }

    /// Charge `frames` to the exchange before allocating them.
    pub(super) fn charge_frames(&self, frames: usize) -> Result<(), Error> {
        charge(&self.quota().frames, frames, self.limits.max_frames as usize)
    }

    pub(super) fn release_frames(&self, frames: usize) {
        self.quota().frames.fetch_sub(frames, Ordering::AcqRel);
    }

    /// Frames reader leases keep pinned: owned ones with another reference, and detached ones
    /// only leases still hold. Every record spans a frame, so this is zero exactly when no lease
    /// on the stream is outstanding. Counted here rather than per lease: an atomic update on
    /// every lease drop cost 5% of small-request throughput.
    pub(crate) fn leased_frames(&self, state: &State) -> u64 {
        let owned = state
            .frames
            .iter()
            .filter(|frame| frame.pool.is_some_and(|index| self.pool.references(index) > 1))
            .count();
        owned as u64 + self.detached.load(Ordering::Acquire)
    }

    /// Record that a client egress reader waits at the published end until the guard drops.
    fn egress_wait(&self) -> EgressWait<'_> {
        self.egress_waiting.fetch_add(1, Ordering::SeqCst);
        self.egress_waits.fetch_add(1, Ordering::SeqCst);
        self.demand.notify_waiters();
        EgressWait(&self.egress_waiting)
    }

    pub(crate) fn last_read(&self) -> Duration {
        Duration::from_millis(self.last_read.load(Ordering::Relaxed))
    }

    /// Raise the last-read time. Expiry samples its time before it locks a stream, so the
    /// sample may be older than a read that finished meanwhile: the time never moves
    /// backwards. It is kept in whole milliseconds, so reads within one millisecond skip the
    /// locked update.
    pub(crate) fn touch(&self, now: Duration) {
        let now = millis(now);
        if now > self.last_read.load(Ordering::Relaxed) {
            self.last_read.fetch_max(now, Ordering::Relaxed);
        }
    }

    /// Frames that invalidation would return to the pool now: owned and unleased.
    pub(crate) fn reclaimable(&self, state: &State) -> usize {
        state
            .frames
            .iter()
            .filter(|frame| frame.pool.is_some_and(|index| self.pool.references(index) == 1))
            .count()
    }

    /// Frames this stream charges to the exchange quota: owned, detached but still leased,
    /// and scratch.
    pub(super) fn live_frames(&self, state: &State) -> usize {
        state.frames.iter().filter(|frame| frame.pool.is_some()).count()
            + self.detached.load(Ordering::Acquire) as usize
            + state.scratch_frames
    }

    /// Reference every frame of a published record for a new lease, or name the terminal
    /// that ends the reader instead.
    fn pin(&self, state: &mut State, record: Record, isolated: bool) -> Result<Pinned, ChargeError> {
        let first = (record.start.frame - state.base_frame) as usize;
        let last = (record.last_frame() - state.base_frame) as usize;
        let frames = (first..=last).map(|index| state.frames[index].pool);
        for frame in frames.clone() {
            match frame {
                None => return Err(Error::Gone.into()),
                Some(index) if self.pool.saturated(index) => return Err(Error::StorageExhausted.into()),
                Some(_) => {}
            }
        }
        // The stream's own references keep every frame allocated while these are added.
        let (low, high) = (state.frames[first].pool, state.frames[last].pool);
        if let (Some(low), Some(high)) = (low, high)
            && low.abs_diff(high) as usize == last - first
            && frames
                .clone()
                .flatten()
                .zip(Pinned::Run { first: low, last: high }.iter())
                .all(|(a, b)| a == b)
        {
            frames.flatten().for_each(|index| self.pool.retain(index));
            return Ok(Pinned::Run { first: low, last: high });
        }
        // A scattered list outlives its reader, so it is charged until the lease frees it.
        let bytes = (last - first + 1) * std::mem::size_of::<u32>();
        if isolated {
            charge(&self.decoding, bytes, DECODER_METADATA_BYTES)?;
        } else {
            self.try_charge_metadata(bytes)?;
            state.external_metadata += bytes;
        }
        let frames: Box<[u32]> = frames.flatten().collect();
        frames.iter().for_each(|&index| self.pool.retain(index));
        Ok(Pinned::Many(frames, isolated))
    }

    /// Give up the stream's reference to a frame; leases keep it pinned until they end.
    fn detach(&self, frame: &mut Frame) {
        if let Some(index) = frame.pool.take() {
            // Count before releasing, so a racing last lease never decrements below zero.
            self.detached.fetch_add(1, Ordering::AcqRel);
            if self.pool.release(index) {
                self.detached.fetch_sub(1, Ordering::AcqRel);
                self.release_frames(1);
            }
        }
    }

    fn tables(state: &State) -> usize {
        state.frames.capacity() * std::mem::size_of::<Frame>() + state.records.capacity() * std::mem::size_of::<Index>()
    }

    fn write_reserved(&self, state: &State, start: Position, mut bytes: &[u8]) -> Result<(), Error> {
        let mut frame_index = (start.frame - state.base_frame) as usize;
        let mut offset = start.offset as usize;
        while !bytes.is_empty() {
            let len = bytes.len().min(FRAME_BYTES - offset);
            let frame = state.frames[frame_index].pool.ok_or(Error::Gone)?;
            // SAFETY: the sole Writer reserved this frame; the locked state prevents invalidation,
            // and this span is strictly after the immutable published end and within the frame.
            unsafe {
                self.pool.write(frame, offset, &bytes[..len]);
            }
            frame_index += 1;
            offset = 0;
            bytes = &bytes[len..];
        }
        Ok(())
    }

    fn publish(&self, state: &mut State, index: Index) {
        if let Some(last) = state.records.back_mut().filter(|last| last.extends(&index)) {
            last.next_sequence = index.next_sequence;
        } else {
            state.records.push_back(index);
        }
        state.next_sequence = index.next_sequence;
        state.end = index.start + index.len;
    }

    pub(crate) fn finish(&self, terminal: Terminal) {
        if terminal == Terminal::Gone {
            self.invalidate();
            return;
        }
        let mut state = self.state.lock();
        // Waiters registered after the first terminal see it when they recheck.
        if state.terminal.is_some() {
            return;
        }
        state.terminal = Some(terminal);
        self.free_final(&mut state);
        let idle = state.idle();
        self.idle.store(idle, Ordering::Release);
        drop(state);
        if idle {
            self.retention.refresh(self);
        }
        self.notify.wake();
        self.stopped.wake();
    }

    pub(crate) fn invalidate(&self) {
        let (mut state, _fence) = self.retention.lock_stable(self);
        self.invalidate_locked(&mut state);
    }

    pub(crate) fn invalidate_locked(&self, state: &mut State) {
        self.invalidated.store(true, Ordering::Release);
        self.idle.store(false, Ordering::Release);
        state.terminal = Some(Terminal::Gone);
        self.free_final(state);
        for frame in &mut state.frames {
            self.detach(frame);
        }
        // Handles can outlive eviction. Free both allocations before returning their charge.
        let metadata = state.reclaimable_metadata();
        state.frames = VecDeque::new();
        state.records = VecDeque::new();
        self.release_metadata(metadata);
        state.slot = None;
        self.release_request(state);
        self.notify.wake();
        self.stopped.wake();
    }

    fn release_request(&self, state: &mut State) {
        if std::mem::take(&mut state.holding)
            && let Some(request) = &self.request
            && request.held.fetch_sub(1, Ordering::AcqRel) == 1
        {
            // The request may have been skipped earlier in the same retention pass.
            self.retention.schedule.retention_dirty();
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Readers, leases and permits hold the stream, so only owned frames and tables remain.
        let mut state = std::mem::replace(self.state.get_mut(), State::empty());
        let frames = self.live_frames(&state);
        let metadata = state.reclaimable_metadata() + state.readers * READER_BYTES + state.external_metadata;
        for frame in &mut state.frames {
            if let Some(index) = frame.pool.take() {
                self.pool.release(index);
            }
        }
        self.release_request(&mut state);
        drop(state);
        self.release_frames(frames);
        self.release_metadata(metadata);
        if self.request.is_none() {
            // Dependents hold their request, so they released their charges first.
            debug_assert_eq!(self.quota.frames.load(Ordering::Acquire), 0, "exchange frames leaked");
            debug_assert_eq!(
                self.quota.metadata.load(Ordering::Acquire),
                0,
                "exchange metadata leaked"
            );
        }
    }
}

struct EgressWait<'a>(&'a AtomicUsize);

impl Drop for EgressWait<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
