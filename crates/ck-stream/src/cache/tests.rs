use super::*;
use std::task::Poll;

use crate::{FRAME_BYTES, Read};

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = 4 * FRAME_BYTES;
    config.header_slots = 8;
    config.workers = 1;
    let store = Store::open(config).unwrap();
    (dir, store)
}

// Dropping a reader also touches its stream, so check these reads before dropping it.
#[test]
fn attach_and_pending_reads_advance_the_clock_before_detach() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::default());
    let store = Store::with_clock(Config::new(dir.path().join("pool")), clock.clone()).unwrap();
    let writer = store.create().unwrap();
    clock.advance(Duration::from_secs(1));
    let mut reader = store.reader(writer.id(), 0).unwrap();
    assert_eq!(writer.stream().last_read(), clock.now());
    for _ in 0..2 {
        clock.advance(Duration::from_secs(1));
        assert!(matches!(reader.try_next(), Poll::Pending));
        assert_eq!(writer.stream().last_read(), clock.now());
    }
}

#[test]
fn empty_store_stops_running_maintenance_after_startup() {
    let (_dir, store) = store();
    // Wait out both one-second startup observations, with extra time for scheduling.
    std::thread::sleep(Duration::from_secs(4));

    let (round, observed) = std::sync::mpsc::channel();
    *store.inner.tick_hook.lock() = Some(Box::new(move || {
        let _ = round.send(());
    }));
    // Installing the hook does not wake the worker. Keep the store alive without calling
    // tick(): a message here could only come from actual background maintenance.
    assert_eq!(
        observed.recv_timeout(Duration::from_millis(2500)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "empty store ran background maintenance after its startup tail"
    );
}

/// The level and fields of every event logged while this is the subscriber.
#[derive(Clone, Default)]
struct Events(Arc<parking_lot::Mutex<Vec<String>>>);

impl tracing::Subscriber for Events {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = event.metadata().level().to_string();
        event.record(&mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
            line.push_str(&format!(" {field}={value:?}"));
        });
        self.0.lock().push(line);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn a_panicking_tick_is_logged_and_the_next_tick_expires_and_decays() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    // More frames than decay keeps warm, so the tick has some to punch.
    config.pool_bytes = Some(256 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.header_slots = 4;
    config.workers = 1;
    let clock = Arc::new(ManualClock::default());
    let mut store = Store::with_clock(config, clock.clone()).unwrap();
    let mut expiring = store.create().unwrap();
    for _ in 0..30 {
        expiring.append(&[1; FRAME_BYTES]).unwrap();
    }
    // Stop the background thread so every tick below runs synchronously on this thread.
    store.schedule.stop();
    store.worker.take().unwrap().join().unwrap();
    *store.inner.tick_hook.lock() = Some(Box::new(|| panic!("injected maintenance panic")));
    let events = Events::default();
    tracing::subscriber::with_default(events.clone(), || store.inner.maintain(true, true));
    let logged = events.0.lock().clone();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].starts_with("ERROR ") && logged[0].contains("phase=\"expiry\""));
    assert!(!logged[0].contains("injected"), "the payload stays out of the log");
    clock.advance(Duration::from_secs(3601));
    for _ in 0..3 {
        store.inner.maintain(true, true);
    }
    assert!(matches!(store.reader(expiring.id(), 0), Err(Error::Gone)));
    assert!(store.inner.pool.cold_frames() > 0, "decay ran after the panic");
    let error = store.shutdown().unwrap_err();
    assert_eq!(error.to_string(), "stream maintenance tick panicked");
}

fn wait_for(timeout: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn observe_wait(store: &Store, timed: bool) -> std::sync::mpsc::Receiver<()> {
    let (waiting, observed) = std::sync::mpsc::channel();
    *store.schedule.wait_hook.lock() = Some((timed, waiting));
    observed
}

fn wait_until_parked(store: &Store) {
    observe_wait(store, false)
        .recv_timeout(Duration::from_secs(6))
        .expect("maintenance did not park");
}

#[test]
fn an_unread_stream_expires_automatically_without_a_tick() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.cache_ttl = Duration::from_millis(80);
    config.workers = 1;
    let store = Store::open(config).unwrap();
    let mut writer = store.create().unwrap();
    assert!(wait_for(Duration::from_secs(3), || writer.stream().is_invalidated()));
    assert!(matches!(writer.append(b"late"), Err(Error::Gone)));
}

#[test]
fn expiry_of_the_last_dependent_rechecks_the_request_skipped_in_that_pass() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.cache_ttl = Duration::from_millis(100);
    config.workers = 1;
    let clock = Arc::new(ManualClock::default());
    let store = Store::with_clock(config, clock.clone()).unwrap();
    let mut request = store.create().unwrap();
    let dependent = store.create_dependent(&request).unwrap();
    // Equal read timestamps put the request first (lower id). Both are overdue in the
    // same scan; after skipping the request, the scan invalidates its last dependent.
    clock.advance(Duration::from_secs(2));
    assert!(wait_for(Duration::from_secs(3), || dependent.stream().is_invalidated()));
    assert!(wait_for(Duration::from_secs(2), || request.stream().is_invalidated()));
    assert!(matches!(request.append(b"late"), Err(Error::Gone)));
}

#[test]
fn a_late_detached_lease_rearms_physical_decay_from_park() {
    // Real tmpfs: logical extent and used frames would not establish physical reclaim.
    let dir = tempfile::tempdir_in("/dev/shm").unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(64 * FRAME_BYTES);
    config.startup_reserve_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = 64 * FRAME_BYTES;
    config.cache_ttl = Duration::from_millis(500);
    config.workers = 1;
    let store = Store::open(config).unwrap();
    let mut writer = store.create().unwrap();
    let first = writer.append(&[0x5a; FRAME_BYTES]).unwrap();
    writer.append(&vec![0x33; 63 * FRAME_BYTES]).unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let Poll::Ready(Some(Read::Record(pinned))) = reader.try_next() else {
        panic!("no first lease")
    };
    let Poll::Ready(Some(Read::Record(late))) = reader.try_next() else {
        panic!("no detached lease")
    };
    let bytes = pinned.chunk(first.start).unwrap();
    drop(reader);
    writer.finish(Terminal::Gone);
    assert!(store.inner.cache.lock().streams.is_empty());
    wait_until_parked(&store);

    let pool = &store.inner.pool;
    let before = pool.backing_blocks();
    drop(late);
    assert!(wait_for(Duration::from_secs(5), || pool.backing_blocks() < before));
    eprintln!("tmpfs backing blocks: {before} -> {}", pool.backing_blocks());
    assert_eq!(bytes, &[0x5a; FRAME_BYTES]);
    assert!((0..4).all(|frame| pool.is_ready(frame, FRAME_BYTES)));
}

#[test]
fn an_interrupted_first_decay_observation_still_reclaims_a_late_detached_lease() {
    let dir = tempfile::tempdir_in("/dev/shm").unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(64 * FRAME_BYTES);
    config.startup_reserve_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = 64 * FRAME_BYTES;
    config.cache_ttl = Duration::from_millis(500);
    config.workers = 1;
    let store = Store::open(config).unwrap();
    let mut writer = store.create().unwrap();
    writer.append(&vec![0x33; 48 * FRAME_BYTES]).unwrap();
    let middle = writer.append(&[0x5a; FRAME_BYTES]).unwrap();
    writer.append(&vec![0x66; 15 * FRAME_BYTES]).unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let Poll::Ready(Some(Read::Record(first))) = reader.try_next() else {
        panic!("no first detached lease")
    };
    let Poll::Ready(Some(Read::Record(pinned))) = reader.try_next() else {
        panic!("no pinned neighbor")
    };
    let Poll::Ready(Some(Read::Record(last))) = reader.try_next() else {
        panic!("no last detached lease")
    };
    let bytes = pinned.chunk(middle.start).unwrap();
    drop(reader);
    writer.finish(Terminal::Gone);
    assert!(store.inner.cache.lock().streams.is_empty());
    wait_until_parked(&store);
    assert!(store.take_reclaim_error().is_none());

    let pool = &store.inner.pool;
    let before = pool.backing_blocks();
    let (parking, parked) = std::sync::mpsc::channel();
    let schedule = store.schedule.clone();
    *store.inner.tick_hook.lock() = Some(Box::new(move || {
        // Observe the next indefinite park only after this scheduled round starts.
        *schedule.wait_hook.lock() = Some((false, parking));
        panic!("injected before first automatic decay observation");
    }));
    drop((first, last));
    parked
        .recv_timeout(Duration::from_secs(6))
        .expect("decay did not return to park after panic");

    let failure = store.take_reclaim_error();
    let after = pool.backing_blocks();
    eprintln!("parked after recovery: {failure:?}; tmpfs backing blocks: {before} -> {after}");
    assert_eq!(failure.unwrap().to_string(), "stream maintenance tick panicked");
    assert_eq!(bytes, &[0x5a; FRAME_BYTES]);
    assert!((0..4).all(|frame| pool.is_ready(frame, FRAME_BYTES)));
    assert!(
        after < before,
        "recovery parked without reclaiming the newly free frames"
    );
}

fn assert_shutdown_joins(mut store: Store) {
    let (done, joined) = std::sync::mpsc::channel();
    let shutdown = std::thread::spawn(move || done.send(store.shutdown()).unwrap());
    joined
        .recv_timeout(Duration::from_secs(2))
        .expect("shutdown did not join")
        .unwrap();
    shutdown.join().unwrap();
}

#[test]
fn shutdown_wakes_and_joins_the_parked_worker() {
    let (_dir, store) = store();
    wait_until_parked(&store);
    assert_shutdown_joins(store);
}

#[test]
fn shutdown_wakes_the_worker_before_a_distant_retention_deadline() {
    let (_dir, store) = store();
    wait_until_parked(&store);
    let timed = observe_wait(&store, true);
    let _writer = store.create().unwrap();
    timed
        .recv_timeout(Duration::from_secs(2))
        .expect("maintenance did not arm TTL");
    assert_shutdown_joins(store);
}

#[test]
fn admission_rearms_retention_with_only_a_kept_stream_cached() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.cache_ttl = Duration::from_millis(250);
    config.workers = 1;
    let store = Store::open(config).unwrap();
    let kept = store.create().unwrap();
    kept.keep_cached();
    wait_until_parked(&store);
    let next = store.create().unwrap();
    assert!(wait_for(Duration::from_secs(2), || next.stream().is_invalidated()));
    assert!(!kept.stream().is_invalidated());
}

#[derive(Clone, Copy, Debug)]
enum Transition {
    Rollback,
    ReleasePrefix,
    Invalidate,
}

/// Victims are `victim` (2 frames) and `canonical` (1 frame). While eviction sits between
/// counting and invalidating, the victim's writer returns its frames to the pool and, if
/// eviction is still planning, `taker` retakes them as scratch.
fn interleave(transition: Transition) {
    let (_dir, store) = store();
    let planning = Arc::new(AtomicBool::new(false));
    let (planned, planned_signal) = std::sync::mpsc::channel();
    let (moved, moved_signal) = std::sync::mpsc::channel::<()>();
    let hook_planning = planning.clone();
    *store.inner.evict_hook.lock() = Some(Box::new(move || {
        hook_planning.store(true, Ordering::Release);
        planned.send(()).unwrap();
        let _ = moved_signal.recv_timeout(Duration::from_millis(500));
        hook_planning.store(false, Ordering::Release);
    }));
    let mut victim = store.create().unwrap();
    let mut canonical = store.create().unwrap();
    canonical.append(&[2; 10]).unwrap();
    canonical.finish(Terminal::Done);
    let mut scratch_owner = store.create().unwrap();
    let _scratch = scratch_owner.begin_scratch(FRAME_BYTES).unwrap();
    let mut allocating = store.create().unwrap();
    let mut taker = store.create().unwrap();
    let victim_id = victim.id();
    std::thread::scope(|scope| {
        let (ready, ready_signal) = std::sync::mpsc::channel();
        let writer = scope.spawn(move || {
            let wait = || {
                ready.send(()).unwrap();
                planned_signal.recv().unwrap();
            };
            let mut closer = victim.allocator();
            match transition {
                Transition::Rollback => {
                    let reservation = victim.begin_record(2 * FRAME_BYTES, 0, 0).unwrap();
                    closer.finish(Terminal::Cancelled);
                    wait();
                    drop(reservation);
                }
                Transition::ReleasePrefix => {
                    let end = victim.append(&[1; 2 * FRAME_BYTES]).unwrap().end;
                    closer.finish(Terminal::Cancelled);
                    wait();
                    victim.release_before(end).unwrap();
                }
                Transition::Invalidate => {
                    victim.append(&[1; 2 * FRAME_BYTES]).unwrap();
                    closer.finish(Terminal::Cancelled);
                    wait();
                    victim.finish(Terminal::Gone);
                }
            }
            // Holding the scratch keeps any frames it took away from the allocation.
            let taken = planning
                .load(Ordering::Acquire)
                .then(|| taker.begin_scratch(2 * FRAME_BYTES).unwrap());
            let _ = moved.send(());
            taken
        });
        ready_signal.recv().unwrap();
        assert!(
            allocating.append(&[3; 3 * FRAME_BYTES]).is_ok(),
            "{transition:?} moved counted frames during eviction"
        );
        assert!(writer.join().unwrap().is_none(), "{transition:?} ran inside eviction");
    });
    assert!(matches!(store.reader(victim_id, 0), Err(Error::Gone)));
    assert!(matches!(store.reader(canonical.id(), 0), Err(Error::Gone)));
    assert_eq!(store.used_frames(), 4);
}

#[test]
fn victims_cannot_move_frames_between_count_and_invalidation() {
    for transition in [Transition::Rollback, Transition::ReleasePrefix, Transition::Invalidate] {
        interleave(transition);
    }
}

#[test]
fn maintenance_keeps_the_first_error_until_it_is_taken() {
    let (_dir, store) = store();
    store.inner.record_failure(io::Error::other("first"));
    store.inner.record_failure(io::Error::other("second"));
    assert_eq!(store.take_reclaim_error().unwrap().to_string(), "first");
    assert!(store.take_reclaim_error().is_none());
    store.inner.record_failure(io::Error::other("third"));
    assert_eq!(store.take_reclaim_error().unwrap().to_string(), "third");
}

#[test]
fn admission_is_refused_while_every_slot_is_claimed() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.header_slots = 1;
    config.workers = 1;
    let store = Store::open(config).unwrap();
    // A racing admission holds the only slot and has not entered the cache yet.
    let slot = store.inner.pool.claim_slot().unwrap();
    assert!(matches!(store.create(), Err(Error::StoreFull)));
    drop(slot);
    assert!(store.create().is_ok());
}

/// The final record goes into the frame its room pins, so another exchange allocating while
/// the record is written cannot take that frame.
#[test]
fn a_final_record_keeps_its_frame_from_a_concurrent_allocation() {
    let (_dir, store) = store();
    let mut producer = store.create().unwrap();
    producer.reserve_final(b"counters".len()).unwrap();
    for _ in 0..3 {
        producer.append(&[1; FRAME_BYTES]).unwrap();
    }
    assert_eq!(store.used_frames(), 4, "the pool is full");
    let mut other = store.create().unwrap();
    let (taken, taken_signal) = std::sync::mpsc::channel();
    *store.inner.allocate_hook.lock() = Some(Box::new(move || {
        taken.send(other.begin_scratch(FRAME_BYTES)).unwrap();
    }));
    producer.release_final();
    let written = producer.append(b"counters");
    drop(store.inner.allocate_hook.lock().take());
    assert!(written.is_ok(), "{written:?}");
    assert!(taken_signal.try_recv().is_err(), "the final record allocated no frame");
    producer.finish(Terminal::Shutdown);
    let mut reader = store.reader(producer.id(), 0).unwrap();
    let mut last = Vec::new();
    while let Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
        last.clear();
        lease.visit(|chunk| last.extend_from_slice(chunk)).unwrap();
    }
    assert_eq!(last, b"counters");
}

#[test]
fn a_second_eviction_uses_frames_freed_by_the_first() {
    let (_dir, store) = store();
    let mut idle = store.create().unwrap();
    idle.append(&[0; 2 * FRAME_BYTES]).unwrap();
    idle.finish(Terminal::Done);
    let mut active = store.create().unwrap();
    active.append(&[0; 2 * FRAME_BYTES]).unwrap();
    let mut first = store.create().unwrap();
    let mut second = store.create().unwrap();
    // Both allocations saw the full pool before the first took the fence.
    assert!(store.inner.pool.allocate(1).is_err());
    first.append(b"first").unwrap();
    assert!(store.inner.evict(Some(second.id()), Need::Frames(1)));
    second.append(b"second").unwrap();
}

#[test]
fn a_second_eviction_uses_the_slot_freed_by_the_first() {
    let (_dir, store) = store();
    let mut request = store.create().unwrap();
    let mut response = store.create_dependent(&request).unwrap();
    request.finish(Terminal::Done);
    response.finish(Terminal::Done);
    let _active: Vec<_> = (2..store.limits().header_slots)
        .map(|_| store.create().unwrap())
        .collect();
    assert!(store.inner.pool.claim_slot().is_none());
    // The first admission evicts a pair and claims only one of its slots.
    let _first = store.create().unwrap();
    assert!(store.inner.evict(None, Need::Slot));
    let _second = store.create().unwrap();
}

#[test]
fn pressure_only_visits_idle_exchanges() {
    for need in [Need::Slot, Need::Frames(1), Need::ResidentFrames(1), Need::Metadata(1)] {
        let (_dir, store) = store();
        let mut request = store.create().unwrap();
        request.append(b"request").unwrap();
        request.finish(Terminal::Done);
        let mut response = store.create_dependent(&request).unwrap();
        response.append(b"prefix").unwrap();
        let mut finished = store.create().unwrap();
        finished.append(b"finished").unwrap();
        finished.finish(Terminal::Done);
        let mut waiting = store.egress_reader(response.id(), 1).unwrap();
        assert!(waiting.try_next().is_pending());
        let _slots: Vec<_> = std::iter::from_fn(|| store.inner.pool.claim_slot()).collect();
        let free = || store.limits().total_metadata_bytes - store.inner.retention.metadata.load(Ordering::Acquire);
        let pressure = || match need {
            Need::Slot => Need::Slot,
            Need::Frames(_) => Need::Frames((store.capacity_frames() - store.used_frames()) as usize + 1),
            Need::ResidentFrames(count) => Need::ResidentFrames(count),
            Need::Metadata(_) => Need::Metadata(free() + 1),
        };
        assert_eq!(store.inner.cache.lock().idle.len(), 1);
        assert!(store.inner.evict(None, pressure()));
        assert!(matches!(store.reader(finished.id(), 0), Err(Error::Gone)));
        let _replacement = store.create().unwrap();
        assert!(waiting.try_next().is_pending());
        drop(waiting);
        assert!(!store.inner.evict(None, pressure()), "producer still running");
        response.append(b"answer").unwrap();
        let reader = store.egress_reader(response.id(), 1).unwrap();
        response.finish(Terminal::Done);
        assert!(!store.inner.evict(None, pressure()), "reader still attached");
        drop(reader);
        let resumed = store.reader(request.id(), 0).unwrap();
        assert!(!store.inner.evict(None, pressure()), "resume holds the exchange");
        drop(resumed);
        assert!(store.inner.evict(None, pressure()));
        assert!(matches!(store.reader(request.id(), 0), Err(Error::Gone)));
        assert!(matches!(store.reader(response.id(), 0), Err(Error::Gone)));
    }
}

#[test]
fn twenty_thousand_running_exchanges_stay_out_of_the_victim_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    assert!(config.header_slots >= 40_000);
    config.header_slots = 40_000;
    config.pool_bytes = Some(4 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    let store = Store::open(config).unwrap();
    let mut running = Vec::new();
    for _ in 0..20_000 {
        let mut request = store.create().unwrap();
        request.finish(Terminal::Done);
        running.push(store.create_dependent(&request).unwrap());
    }
    assert!(store.inner.cache.lock().idle.is_empty());
    assert!(matches!(store.create(), Err(Error::StoreFull)));
    let mut last = running.pop().unwrap();
    last.finish(Terminal::Done);
    assert_eq!(store.inner.cache.lock().idle.len(), 1);
    let _new = store.create().unwrap();
    assert!(matches!(store.reader(last.id(), 0), Err(Error::Gone)));
}
