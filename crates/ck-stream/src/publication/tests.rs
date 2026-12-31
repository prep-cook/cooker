use super::{
    metadata::{MIN_GROWTH, table_capacity},
    *,
};

/// Pushes `count` entries one by one and returns every capacity a growth step chose.
fn steps(count: usize, budget: usize) -> Vec<usize> {
    let mut entries = VecDeque::<u64>::new();
    let mut capacities = Vec::new();
    for value in 0..count as u64 {
        let before = entries.capacity();
        let needed = entries.len() + 1;
        let capacity = table_capacity(&entries, needed, budget).unwrap();
        entries.try_reserve_exact(capacity - entries.len()).unwrap();
        if entries.capacity() != before {
            capacities.push(entries.capacity());
        }
        entries.push_back(value);
    }
    capacities
}

#[test]
fn metadata_tables_grow_by_a_quarter_with_a_floor() {
    let capacities = steps(100_000, usize::MAX);
    // Small tables take the floor rather than one entry per push.
    assert_eq!(capacities[..3], [5, 10, 15]);
    for pair in capacities.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        // `needed` is `before + 1`: a quarter of it, never a doubling.
        assert_eq!(after, before + 1 + ((before + 1) / 4).max(MIN_GROWTH));
    }
    // Geometric growth: about log(100,000) / log(1.25) steps, so pushes stay O(1) amortized.
    assert!(capacities.len() <= 50, "{} steps", capacities.len());
}

#[test]
fn metadata_tables_stop_at_the_budget() {
    let budget = 100 * std::mem::size_of::<u64>();
    assert_eq!(*steps(100, budget).last().unwrap(), 100);
    let (_dir, store) = small_store();
    let mut writer = store.create().unwrap();
    let _held = writer
        .reserve_metadata(writer.stream.metadata_available() - budget)
        .unwrap();
    let mut state = writer.stream.state.lock();
    assert!(matches!(
        reserve_metadata(&writer.stream, &mut state, 0, budget / size_of::<Index>() + 1),
        Err(ChargeError::Failed(Error::StorageExhausted))
    ));
    assert_eq!(state.records.capacity(), 0);
}

fn small_store() -> (tempfile::TempDir, crate::Store) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(32 << 20);
    config.workers = 1;
    // Pressure tests fill the store with one permit, regardless of the host cgroup.
    let mut limits = config.resolve().unwrap();
    limits.max_metadata_bytes = 16 << 20;
    limits.total_metadata_bytes = limits.max_metadata_bytes;
    let clock = Arc::new(crate::ManualClock::default());
    let store = crate::Store::start(&config, limits, clock, std::time::Instant::now(), false).unwrap();
    (dir, store)
}

#[test]
fn metadata_pressure_evicts_only_the_oldest() {
    let (_dir, store) = small_store();
    let mut oldest = store.create().unwrap();
    oldest.append(b"old").unwrap();
    oldest.finish(Terminal::Done);
    let mut next = store.create().unwrap();
    next.append(b"next").unwrap();
    next.finish(Terminal::Done);
    let mut kept = store.create().unwrap();
    kept.keep_cached();
    let tables = Stream::tables(&oldest.stream.state.lock());
    let _permit = kept
        .reserve_metadata(store.limits().total_metadata_bytes - 2 * tables)
        .unwrap();
    let mut writer = store.create().unwrap();
    writer.append(b"new").unwrap();
    assert!(oldest.stream.is_invalidated());
    // An obsolete request must not evict another stream to pay for a dependency.
    assert!(matches!(store.create_dependent(&oldest), Err(Error::Gone)));
    assert!(!next.stream.is_invalidated());
    assert_eq!(store.used_frames(), 2);
}

#[test]
fn metadata_pressure_without_a_victim_refuses_the_append() {
    let (_dir, store) = small_store();
    let mut kept = store.create().unwrap();
    kept.keep_cached();
    kept.append(b"kept").unwrap();
    let _permit = kept.reserve_metadata(kept.stream.metadata_available()).unwrap();
    let mut writer = store.create().unwrap();
    assert!(matches!(writer.append(b"new"), Err(Error::StoreFull)));
    assert!(!kept.stream.is_invalidated());
    assert_eq!(writer.stream.state.lock().terminal, Some(Terminal::StorageExhausted));
}

fn total(writer: &Writer) -> usize {
    writer.stream.retention.metadata.load(Ordering::Acquire)
}

#[test]
fn metadata_follows_cached_streams_until_release() {
    for ending in [
        Some(Terminal::Done),
        Some(Terminal::Cancelled),
        None,
        Some(Terminal::Gone),
    ] {
        let (_dir, mut store) = small_store();
        let mut writer = store.create().unwrap();
        let retention = writer.stream.retention.clone();
        writer.append(b"record").unwrap();
        let tables = Stream::tables(&writer.stream.state.lock());
        assert_eq!(total(&writer), tables);
        assert!(tables > 0);
        let reader = store.reader(writer.id(), 0).unwrap();
        let permit = writer.reserve_metadata(123).unwrap();
        let scratch = writer.begin_scratch(1).unwrap();
        let dependent = store.create_dependent(&writer).unwrap();
        writer.reserve_final(1).unwrap();
        assert_eq!(total(&writer), writer.stream.quota().metadata.load(Ordering::Acquire));
        assert!(total(&writer) > tables + READER_BYTES + 123 + DEPENDENCY_BYTES);
        if let Some(end) = ending {
            writer.finish(end);
        }
        drop((writer, scratch, reader, permit, dependent));
        let cached = if ending == Some(Terminal::Gone) { 0 } else { tables };
        assert_eq!(retention.metadata.load(Ordering::Acquire), cached + DEPENDENCY_BYTES);
        store.shutdown().unwrap();
        assert_eq!(retention.metadata.load(Ordering::Acquire), 0, "{ending:?}");
    }
}

#[test]
fn metadata_growth_skips_leased_units_then_reclaims_them() {
    let (_dir, store) = small_store();
    let mut request = store.create().unwrap();
    request.append(b"request").unwrap();
    let mut response = store.create_dependent(&request).unwrap();
    response.append(b"response").unwrap();
    request.finish(Terminal::Done);
    response.finish(Terminal::Done);
    let mut reader = store.reader(response.id(), 0).unwrap();
    let std::task::Poll::Ready(Some(Read::Record(lease))) = reader.try_next() else {
        panic!("expected a record");
    };
    drop(reader);
    let mut other = store.create().unwrap();
    other.append(b"other").unwrap();
    other.finish(Terminal::Done);
    let mut running = store.create().unwrap();
    for n in 1..=5 {
        running.append(&[0; 5][..n]).unwrap();
    }
    let mut filler = store.create().unwrap();
    let limit = store.limits().total_metadata_bytes;
    let mut permit = filler.reserve_metadata(limit - total(&running)).unwrap();
    running.append(b"sixth!").unwrap();
    assert!(other.stream.is_invalidated());
    assert!(!request.stream.is_invalidated());
    assert!(lease.chunk(lease.record().start).is_ok());
    drop(lease);
    permit.resize(permit.bytes() + limit - total(&running) + 1).unwrap();
    assert!(request.stream.is_invalidated());
    assert!(response.stream.is_invalidated());
    assert!(!running.stream.is_invalidated());
    drop(permit);
    let reader = store.reader(running.id(), 0).unwrap();
    running.finish(Terminal::Gone);
    assert_eq!(total(&running), READER_BYTES);
    drop(reader);
    assert_eq!(total(&running), 0);
}

#[test]
fn metadata_pressure_retries_each_reservation_outside_stream_locks() {
    for kind in ["reader", "scratch", "dependency", "final"] {
        let (_dir, store) = small_store();
        let mut cached = store.create().unwrap();
        cached.append(b"old").unwrap();
        cached.finish(Terminal::Done);
        let mut kept = store.create().unwrap();
        kept.keep_cached();
        let limit = store.limits().total_metadata_bytes;
        let permit = kept.reserve_metadata(limit - total(&cached)).unwrap();
        let mut writer = store.create().unwrap();
        match kind {
            "reader" => drop(store.reader(writer.id(), 0).unwrap()),
            "scratch" => drop(writer.begin_scratch(1).unwrap()),
            "dependency" => store.create_dependent(&writer).unwrap().finish(Terminal::Gone),
            _ => {
                writer.reserve_final(1).unwrap();
                let _rest = kept.reserve_metadata(limit - total(&writer)).unwrap();
                writer.release_final();
                writer.append(b"x").unwrap();
                assert_eq!(total(&writer), limit);
                writer.finish(Terminal::Gone);
            }
        }
        assert!(cached.stream.is_invalidated(), "{kind}");
        drop(permit);
        assert_eq!(total(&writer), 0, "{kind}");
    }
}

#[test]
fn concurrent_metadata_charges_stay_within_the_shared_budget() {
    let (_dir, store) = small_store();
    let observer = store.create().unwrap();
    let limit = store.limits().total_metadata_bytes;
    let amount = limit / 4;
    let start = std::sync::Barrier::new(16);
    let mut writers: Vec<_> = (0..16).map(|_| store.create().unwrap()).collect();
    let permits = std::thread::scope(|scope| {
        let jobs: Vec<_> = writers
            .iter_mut()
            .map(|writer| {
                scope.spawn(|| {
                    start.wait();
                    let held = writer.reserve_metadata(amount);
                    assert!(total(writer) <= limit);
                    held
                })
            })
            .collect();
        jobs.into_iter()
            .filter_map(|job| match job.join().unwrap() {
                Ok(permit) => Some(permit),
                Err(Error::StoreFull) => None,
                Err(error) => panic!("{error}"),
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(permits.len(), 4);
    assert_eq!(total(&observer), permits.len() * amount);
    drop(permits);
    assert_eq!(total(&observer), 0);
}

#[test]
fn metadata_pressure_spares_the_response_while_rebuilding_its_request() {
    let (_dir, store) = small_store();
    let mut request = store.create().unwrap();
    request.append(b"request").unwrap();
    request.finish(Terminal::Done);
    let mut response = store.create_dependent(&request).unwrap();
    response.append(b"stored").unwrap();
    response.finish(Terminal::Done);
    let mut newer = store.create().unwrap();
    newer.append(b"newer").unwrap();
    newer.finish(Terminal::Done);
    let mut filler = store.create().unwrap();
    let free = store.limits().total_metadata_bytes - total(&request);
    let _permit = filler.reserve_metadata(free - READER_BYTES).unwrap();

    // Retrieval rebuilds the request document before opening the response reader.
    let records = store.reader(request.id(), 0).unwrap();
    let _document = request.allocator().reserve_metadata(1).unwrap();
    drop(records);
    let mut reader = store.egress_reader(response.id(), 0).unwrap();
    let std::task::Poll::Ready(Some(Read::Record(lease))) = reader.try_next() else {
        panic!("expected the stored response");
    };
    assert_eq!(lease.chunk(lease.record().start).unwrap(), b"stored");
    assert!(newer.stream.is_invalidated());
}

#[test]
fn metadata_pressure_counts_free_bytes_toward_the_reservation() {
    let (_dir, store) = small_store();
    let mut cached = store.create().unwrap();
    cached.append(b"cached").unwrap();
    cached.finish(Terminal::Done);
    let reclaimable = total(&cached);
    let limit = store.limits().total_metadata_bytes;
    let mut writer = store.create().unwrap();
    let _held = writer.reserve_metadata(limit - reclaimable - 1).unwrap();
    let _permit = writer.reserve_metadata(reclaimable + 1).unwrap();
    assert!(cached.stream.is_invalidated());
    assert_eq!(total(&writer), limit);
}

#[test]
fn metadata_growth_takes_only_required_entries_before_eviction() {
    for first in [true, false] {
        let (_dir, store) = small_store();
        let mut cached = store.create().unwrap();
        cached.append(b"cached").unwrap();
        cached.finish(Terminal::Done);
        let mut writer = store.create().unwrap();
        if !first {
            cached.keep_cached();
            for n in 1..=5 {
                writer.append(&[0; 5][..n]).unwrap();
            }
        }
        let needed = std::mem::size_of::<Index>() + usize::from(first) * std::mem::size_of::<Frame>();
        let limit = store.limits().total_metadata_bytes;
        let mut filler = store.create().unwrap();
        let _held = filler.reserve_metadata(limit - total(&writer) - needed).unwrap();
        writer.append(b"record").unwrap();
        assert!(!cached.stream.is_invalidated());
        assert_eq!(total(&writer), limit);
    }
}

#[test]
fn isolated_decoding_has_its_own_ceiling_and_releases_it() {
    let (_dir, store) = small_store();
    let mut writer = store.create().unwrap();
    writer.append(b"finished").unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    writer.finish(Terminal::Done);
    let mut other = store.create().unwrap();
    let shared = store.limits().total_metadata_bytes;
    let _held = other.reserve_metadata(shared - total(&writer)).unwrap();
    assert!(matches!(writer.allocator().reserve_metadata(1), Err(Error::StoreFull)));
    let mut decoder = reader.isolated_decoder(&writer);
    let limit = 8 << 20;
    let mut all = decoder.reserve_metadata(limit).unwrap();
    assert!(matches!(decoder.reserve_metadata(1), Err(Error::StorageExhausted)));
    all.resize(limit - 1).unwrap();
    assert!(matches!(all.resize(usize::MAX), Err(Error::StorageExhausted)));
    assert_eq!(all.bytes(), limit - 1);
    let last = decoder.reserve_metadata(1).unwrap();
    drop((last, all));
    assert!(decoder.reserve_metadata(limit).is_ok());
    assert_eq!(total(&writer), shared);
}

#[test]
fn continuation_tables_keep_the_stored_generation_but_charge_the_new_exchange() {
    let (_dir, store) = small_store();
    let mut stored = store.create().unwrap();
    let target = store.create().unwrap();
    let mut decoder = stored.decoder_for(&target).unwrap();
    let mut table = decoder.reserve_metadata(64).unwrap();
    assert_eq!(table.stream_id(), stored.id());
    assert_eq!(stored.stream.metadata_available(), store.limits().max_metadata_bytes);
    assert_eq!(
        target.stream.metadata_available(),
        store.limits().max_metadata_bytes - 64
    );
    stored.finish(Terminal::Gone);
    assert!(matches!(table.resize(128), Err(Error::Gone)));
    drop(table);
    assert_eq!(store.used_metadata_bytes(), 0);
}

#[test]
fn continuation_counts_only_inputs_pinned_during_expansion() {
    let (_dir, store) = small_store();
    let mut stored = store.create().unwrap();
    stored.append(b"request").unwrap();
    let mut response = store.create_dependent(&stored).unwrap();
    response.append(b"response").unwrap();
    stored.finish(Terminal::Done);
    response.finish(Terminal::Done);
    let mut upload = store.create().unwrap();
    upload.append(b"next").unwrap();
    let mut target = store.create().unwrap();
    let available = store.limits().total_metadata_bytes - store.used_metadata_bytes() - 2 * READER_BYTES;
    let document = upload.reserve_metadata(64).unwrap();
    let reader = store.reader(response.id(), 0).unwrap();
    let mut other = store.create().unwrap();
    let held = other.reserve_metadata(128).unwrap();
    let result = target.expand_from(&upload, &stored, &response, |target, _, _| {
        let mut table = target.reserve_metadata(1)?;
        drop(document);
        assert!(matches!(table.resize(available), Err(Error::StoreFull)));
        std::thread::spawn(move || {
            drop(held);
            other.finish(Terminal::Gone);
        })
        .join()
        .unwrap();
        // The last unrelated reader can still release its slot.
        assert!(matches!(table.resize(available), Err(Error::StoreFull)));
        drop(reader);
        table.resize(available)?;
        table.resize(available + 1)
    });
    assert!(matches!(result, Err(Error::StorageExhausted)));
    // Once expansion ends, the stored turn can be evicted to make room.
    target
        .allocator()
        .reserve_metadata(available + 2 * READER_BYTES + 1)
        .unwrap();
    assert!(stored.stream.is_invalidated());
}

#[test]
fn large_usage_event_boundary_including_final_room() {
    let (_dir, store) = small_store();
    let mut writer = store.create().unwrap();
    let limit = 16 << 20;
    let bytes = vec![b'a'; limit + 1];
    assert!(matches!(writer.append(&bytes), Err(Error::InvalidRecord)));
    assert!(matches!(writer.reserve_final(limit + 1), Err(Error::InvalidRecord)));
    assert_eq!(writer.committed().frame, 0);
    writer.reserve_final(limit).unwrap();
    writer.release_final();
    assert_eq!(writer.append(&bytes[..limit]).unwrap().len(), limit as u64);
}
