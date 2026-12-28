use ck_stream::{Config, Error, FRAME_BYTES, ManualClock, Read, Store, Terminal};
use std::{sync::Arc, task::Poll, time::Duration};

fn store(frames: usize) -> (tempfile::TempDir, Store, Arc<ManualClock>) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(frames * FRAME_BYTES);
    config.max_event_bytes = 4 * FRAME_BYTES;
    config.header_slots = 32;
    config.workers = 2;
    let clock = Arc::new(ManualClock::default());
    let store = Store::with_clock(config, clock.clone()).unwrap();
    (dir, store, clock)
}

fn lease(reader: &mut ck_stream::Reader) -> ck_stream::Lease {
    match reader.try_next() {
        Poll::Ready(Some(Read::Record(lease))) => lease,
        _ => panic!("expected record"),
    }
}

fn terminal(reader: &mut ck_stream::Reader, expected: Terminal) {
    match reader.try_next() {
        Poll::Ready(Some(Read::Terminal(actual))) => assert_eq!(actual, expected),
        _ => panic!("expected terminal"),
    }
    assert!(matches!(reader.try_next(), Poll::Ready(None)));
}

#[test]
fn incomplete_record_is_invisible_and_abandoned_frames_are_reusable() {
    let (_dir, store, _) = store(4);
    let mut writer = store.create().unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    {
        let mut record = writer.begin_record(FRAME_BYTES + 8, 1, 2).unwrap();
        record.write(b"data: ").unwrap();
        assert!(matches!(reader.try_next(), Poll::Pending));
        assert!(matches!(record.commit(), Err(Error::IncompleteRecord)));
    }
    assert_eq!(store.used_frames(), 0);
    writer.append(b"data: complete\n\n").unwrap();
    let read = lease(&mut reader);
    assert_eq!(read.chunk(read.record().start).unwrap(), b"data: complete\n\n");
    writer.finish(Terminal::Done);
    terminal(&mut reader, Terminal::Done);
}

#[test]
fn incomplete_commit_keeps_the_reservation_writable() {
    let (_dir, store, _) = store(4);
    let mut writer = store.create().unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let mut record = writer.begin_record(12, 0, 0).unwrap();
    record.write(b"data: ").unwrap();
    assert!(matches!(record.commit(), Err(Error::IncompleteRecord)));
    record.write(b"done\n\n").unwrap();
    let committed = record.commit().unwrap();
    assert!(matches!(record.commit(), Err(Error::Closed)));
    assert!(matches!(record.write(b""), Err(Error::Closed)));
    drop(record);
    let read = lease(&mut reader);
    assert_eq!(read.record(), committed);
    assert_eq!(read.chunk(committed.start).unwrap(), b"data: done\n\n");
    assert!(matches!(reader.try_next(), Poll::Pending));
}

/// Stands for the kind of custom `data` records; kinds are opaque to the store, and 1 stands
/// for text events.
const DATA: u32 = 10;

/// Which pool frames a record takes.
#[derive(Clone, Copy, Debug)]
enum Taken {
    Fresh,
    /// Frames a scratch lease just released in rising order, which come back falling.
    Released,
    /// Not neighbours: another stream took the frame after the record's first.
    Interleaved,
}

#[test]
fn records_span_frames() {
    // (bytes before the record, record length, kind, frames taken): text and data records
    // start at the published end, whatever frame offset that is, and read back byte for byte
    // from whichever pool frames hold them.
    let rows = [
        (FRAME_BYTES - 3, 9, 1, Taken::Fresh),
        (FRAME_BYTES - 3, 9, DATA, Taken::Fresh),
        (FRAME_BYTES - 1, 2 * FRAME_BYTES + 5, DATA, Taken::Fresh),
        (FRAME_BYTES, FRAME_BYTES, DATA, Taken::Fresh),
        (17, 3 * FRAME_BYTES, 1, Taken::Fresh),
        (FRAME_BYTES, 3 * FRAME_BYTES, DATA, Taken::Released),
        (17, 2 * FRAME_BYTES, DATA, Taken::Interleaved),
    ];
    for (before, len, kind, taken) in rows {
        let (_dir, store, _) = store(8);
        let mut writer = store.create().unwrap();
        writer.append(&vec![b'a'; before]).unwrap();
        let mut other = store.create().unwrap();
        match taken {
            Taken::Fresh => {}
            Taken::Released => {
                let mut scratch = writer.begin_scratch(3 * FRAME_BYTES).unwrap();
                scratch.write(&[b'c'; 3 * FRAME_BYTES]).unwrap();
                drop(scratch.complete().unwrap());
            }
            Taken::Interleaved => drop(other.append(b"b").unwrap()),
        }
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut record = writer.begin_record(len, kind, 7).unwrap();
        let (head, tail) = bytes.split_at(len / 3);
        record.write(head).unwrap();
        record.write(tail).unwrap();
        let committed = record.commit().unwrap();
        drop(record);
        let start = committed.start;
        assert_eq!(
            (start.frame as usize, start.offset as usize),
            (before / FRAME_BYTES, before % FRAME_BYTES),
            "{before} {len} {kind} {taken:?}"
        );
        let mut reader = store.reader(writer.id(), 1).unwrap();
        let read = lease(&mut reader);
        let mut actual = Vec::new();
        read.visit(|span| actual.extend_from_slice(span)).unwrap();
        assert_eq!(actual, bytes, "{before} {len} {kind} {taken:?}");
        let mut chunked = Vec::new();
        let mut position = start;
        while chunked.len() < len {
            let chunk = read.chunk(position).unwrap();
            chunked.extend_from_slice(chunk);
            position.frame += 1;
            position.offset = 0;
        }
        assert_eq!(chunked, bytes, "{before} {len} {kind} {taken:?}");
        assert_eq!((read.record().kind, read.record().correlation), (kind, 7));
        let mut stale = read.record().start;
        stale.generation += 1;
        assert!(matches!(read.chunk(stale), Err(Error::InvalidPosition)));
    }
}

#[test]
fn short_data_records_share_frames() {
    // (records, length): N consecutive data records occupy at most their total length plus
    // one frame, whatever the published end was when they began.
    for (count, len) in [
        (64, 7),
        (300, 61),
        (20, 1_000),
        (5, FRAME_BYTES - 1),
        (3, FRAME_BYTES + 1),
    ] {
        let (_dir, store, _) = store(16);
        let mut writer = store.create().unwrap();
        writer.append(&[b't'; 5]).unwrap();
        let before = store.used_frames() as usize;
        for index in 0..count {
            let mut record = writer.begin_record(len, DATA, index as u32).unwrap();
            record.write(&vec![b'd'; len]).unwrap();
            record.commit().unwrap();
        }
        let frames = store.used_frames() as usize - before;
        assert!(
            frames * FRAME_BYTES <= count * len + FRAME_BYTES,
            "{count} × {len} bytes took {frames} new frames"
        );
    }
}

#[test]
fn disconnect_preserves_complete_prefix_and_terminal_for_resume() {
    let (_dir, store, _) = store(8);
    let mut writer = store.create().unwrap();
    writer.append(b"first").unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    drop(lease(&mut reader));
    drop(reader);
    writer.append(b"second").unwrap();
    writer.finish(Terminal::UpstreamError);
    let mut resumed = store.reader(writer.id(), 1).unwrap();
    let read = lease(&mut resumed);
    assert_eq!(read.chunk(read.record().start).unwrap(), b"second");
    terminal(&mut resumed, Terminal::UpstreamError);
    assert!(matches!(store.reader(writer.id(), 3), Err(Error::InvalidPosition)));
}

#[test]
fn attached_readers_refresh_ttl_but_writes_do_not_and_disconnected_streams_expire() {
    let (_dir, store, clock) = store(8);
    let mut read_writer = store.create().unwrap();
    let mut unread = store.create().unwrap();
    read_writer.append(b"read").unwrap();
    unread.append(b"unread").unwrap();
    clock.advance(Duration::from_secs(3599));
    store.tick().unwrap();
    let mut reader = store.reader(read_writer.id(), 0).unwrap();
    drop(lease(&mut reader));
    unread.append(b"write is not read").unwrap();
    clock.advance(Duration::from_secs(2));
    store.tick().unwrap();
    assert!(matches!(store.reader(unread.id(), 0), Err(Error::Gone)));
    clock.advance(Duration::from_secs(7200));
    store.tick().unwrap();
    assert!(matches!(reader.try_next(), Poll::Pending));
    drop(reader);
    clock.advance(Duration::from_secs(3599));
    store.tick().unwrap();
    // Attach itself restarts the expiry clock, even without acquiring a record.
    let reader = store.reader(read_writer.id(), 1).unwrap();
    drop(reader);
    clock.advance(Duration::from_secs(2));
    store.tick().unwrap();
    let mut reader = store.reader(read_writer.id(), 1).unwrap();
    clock.advance(Duration::from_secs(3599));
    assert!(matches!(reader.try_next(), Poll::Pending));
    drop(reader);
    clock.advance(Duration::from_secs(3601));
    store.tick().unwrap();
    assert!(matches!(store.reader(read_writer.id(), 0), Err(Error::Gone)));
}

#[test]
fn pressure_evicts_oldest_read_not_oldest_created_and_never_reuses_a_lease() {
    let (_dir, store, clock) = store(4);
    let mut first = store.create().unwrap();
    first.append(&vec![1; FRAME_BYTES]).unwrap();
    clock.advance(Duration::from_secs(1));
    let mut second = store.create().unwrap();
    second.append(&vec![2; FRAME_BYTES]).unwrap();
    let mut second_reader = store.reader(second.id(), 0).unwrap();
    let pinned = lease(&mut second_reader);
    second.finish(Terminal::Done);
    drop(second_reader);
    let borrowed = pinned.chunk(pinned.record().start).unwrap();
    clock.advance(Duration::from_secs(1));
    let mut first_reader = store.reader(first.id(), 0).unwrap();
    drop(lease(&mut first_reader));
    drop(first_reader);
    first.finish(Terminal::Done);
    let mut allocating = store.create().unwrap();
    allocating.append(&vec![3; 3 * FRAME_BYTES]).unwrap();
    // second was read least recently, but its lease means eviction would return nothing.
    assert!(matches!(store.reader(first.id(), 0), Err(Error::Gone)));
    assert_eq!(borrowed, vec![2; FRAME_BYTES]);
    assert_eq!(pinned.chunk(pinned.record().start).unwrap(), borrowed);
    drop(pinned);
    terminal(&mut store.reader(second.id(), 1).unwrap(), Terminal::Done);
    assert_eq!(store.used_frames(), 4);
}

#[test]
fn pinned_capacity_fails_visibly_without_overwrite_and_keeps_prefix() {
    let (_dir, store, _) = store(4);
    let mut first = store.create().unwrap();
    first.append(&vec![9; 4 * FRAME_BYTES]).unwrap();
    let mut reader = store.reader(first.id(), 0).unwrap();
    let pinned = lease(&mut reader);
    let bytes = pinned.chunk(pinned.record().start).unwrap();
    let mut second = store.create().unwrap();
    let mut failed_reader = store.reader(second.id(), 0).unwrap();
    assert!(matches!(second.append(b"cannot fit"), Err(Error::StoreFull)));
    terminal(&mut failed_reader, Terminal::StorageExhausted);
    // The pinned stream would return no frame, so pressure leaves it readable.
    assert!(matches!(reader.try_next(), Poll::Pending));
    assert_eq!(bytes, vec![9; FRAME_BYTES]);
    drop(pinned);
    assert_eq!(store.used_frames(), 4);
    first.finish(Terminal::Done);
    terminal(&mut reader, Terminal::Done);
}

#[test]
fn per_stream_quota_does_not_evict_others_and_error_follows_prefix() {
    let (_dir, store, _) = store(4);
    let mut writer = store.create().unwrap();
    writer.append(&vec![7; 4 * FRAME_BYTES]).unwrap();
    assert!(matches!(writer.append(b"over quota"), Err(Error::StorageExhausted)));
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let read = lease(&mut reader);
    let mut count = 0;
    read.visit(|span| {
        assert!(span.iter().all(|b| *b == 7));
        count += span.len();
    })
    .unwrap();
    assert_eq!(count, 4 * FRAME_BYTES);
    terminal(&mut reader, Terminal::StorageExhausted);
}

#[test]
fn pressure_never_invalidates_streams_that_free_nothing() {
    let (_dir, store, _) = store(4);
    let mut owner = store.create().unwrap();
    let scratch = owner.begin_scratch(4 * FRAME_BYTES).unwrap();
    let mut waiting = store.create().unwrap();
    let mut allocating = store.create().unwrap();
    assert!(matches!(allocating.append(&[1; 10]), Err(Error::StoreFull)));
    assert!(store.reader(owner.id(), 0).is_ok());
    assert!(store.reader(waiting.id(), 0).is_ok());
    drop(scratch);
    waiting.append(&[2; 10]).unwrap();
}

#[test]
fn pressure_skips_leased_victims_until_their_frames_can_return() {
    let (_dir, store, _) = store(4);
    let mut pinned = store.create().unwrap();
    for _ in 0..4 {
        pinned.append(&[7; FRAME_BYTES]).unwrap();
    }
    let mut reader = store.reader(pinned.id(), 0).unwrap();
    let leases: Vec<_> = (0..4).map(|_| lease(&mut reader)).collect();
    pinned.finish(Terminal::Done);
    drop(reader);
    let mut waiting = store.create().unwrap();
    let mut allocating = store.create().unwrap();
    assert!(matches!(allocating.append(&[1; 10]), Err(Error::StoreFull)));
    assert!(store.reader(waiting.id(), 0).is_ok());
    assert_eq!(leases[3].chunk(leases[3].record().start).unwrap(), &[7; FRAME_BYTES]);
    drop(leases);
    // Without leases the least recently read stream returns its frames and is evicted.
    waiting.append(&[2; 10]).unwrap();
    assert!(matches!(store.reader(pinned.id(), 0), Err(Error::Gone)));
}

#[test]
fn pressure_fails_without_eviction_when_victims_cannot_cover_the_reservation() {
    let (_dir, store, _) = store(4);
    let mut pinned = store.create().unwrap();
    pinned.append(&[7; 3 * FRAME_BYTES]).unwrap();
    let mut reader = store.reader(pinned.id(), 0).unwrap();
    let pin = lease(&mut reader);
    let mut small = store.create().unwrap();
    small.append(&[8; 10]).unwrap();
    small.finish(Terminal::Done);
    let mut allocating = store.create().unwrap();
    assert!(matches!(
        allocating.begin_scratch(2 * FRAME_BYTES),
        Err(Error::StoreFull)
    ));
    assert!(store.reader(small.id(), 0).is_ok());
    assert!(pin.chunk(pin.record().start).is_ok());
    assert_eq!(store.used_frames(), 4);
}

#[test]
fn header_slot_exhaustion_evicts_the_least_recently_read_stream() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(64 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.workers = 1;
    config.header_slots = 4;
    let clock = Arc::new(ManualClock::default());
    let store = Store::with_clock(config, clock.clone()).unwrap();
    let finished = || {
        let mut writer = store.create().unwrap();
        writer.finish(Terminal::Done);
        writer.id()
    };
    let first = finished();
    let mut second = store.create().unwrap();
    let kept = second.append(b"kept").unwrap();
    second.finish(Terminal::Done);
    let mut second_reader = store.reader(second.id(), 0).unwrap();
    let rest: Vec<_> = (2..4).map(|_| finished()).collect();
    clock.advance(Duration::from_secs(1));
    drop(store.reader(first, 0).unwrap());
    let mut admitted = store.create().unwrap();
    admitted.append(b"reuses the freed header slot").unwrap();
    assert_eq!(lease(&mut second_reader).record(), kept);
    terminal(&mut second_reader, Terminal::Done);
    assert_eq!(second.committed(), kept.end);
    assert!(store.reader(second.id(), 0).is_ok());
    assert!(store.reader(first, 0).is_ok());
    assert!(matches!(store.reader(rest[0], 0), Err(Error::Gone)));
    assert!(store.reader(rest[1], 0).is_ok());
}

#[tokio::test]
async fn notification_registration_cannot_lose_publication_or_cancellation() {
    let (_dir, store, _) = store(8);
    let mut writer = store.create().unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let task = tokio::spawn(async move {
        for expected in 0..128u8 {
            let Some(Read::Record(read)) = reader.next().await else {
                panic!("missing record")
            };
            assert_eq!(read.chunk(read.record().start).unwrap(), &[expected]);
        }
        assert!(matches!(
            reader.next().await,
            Some(Read::Terminal(Terminal::ProducerLost))
        ));
        assert!(reader.next().await.is_none());
    });
    for byte in 0..128u8 {
        writer.append(&[byte]).unwrap();
        tokio::task::yield_now().await;
    }
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn only_a_waiting_client_egress_reader_demands_publication() {
    // (client egress reader, demand resolves): a runtime reader, such as a usage reader,
    // waits at the published end without asking the producer to publish early.
    for (egress, demanded) in [(true, true), (false, false)] {
        let (_dir, store, _) = store(4);
        let mut writer = store.create().unwrap();
        writer.append(b"first").unwrap();
        let attach: fn(&Store, u64, u64) -> Result<ck_stream::Reader, Error> =
            if egress { Store::egress_reader } else { Store::reader };
        let mut reader = attach(&store, writer.id(), 0).unwrap();
        // A reader with a record to take is not waiting.
        assert!(matches!(reader.next().await, Some(Read::Record(_))));
        let quiet = Duration::from_millis(50);
        assert!(tokio::time::timeout(quiet, writer.demand(0)).await.is_err());
        let waiting = tokio::spawn(async move { matches!(reader.next().await, Some(Read::Record(_))) });
        let demand = tokio::time::timeout(Duration::from_millis(500), writer.demand(0)).await;
        assert_eq!(demand.is_ok(), demanded, "egress {egress}");
        if let Ok(served) = demand {
            // The same wait is served once: publishing nothing does not demand again.
            assert!(tokio::time::timeout(quiet, writer.demand(served)).await.is_err());
        }
        writer.append(b"second").unwrap();
        assert!(waiting.await.unwrap());
    }
}

#[test]
fn shutdown_preserves_mapping_until_last_borrow_and_refuses_admission() {
    let (_dir, mut store, _) = store(8);
    let mut writer = store.create().unwrap();
    writer.append(b"retained").unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let pinned = lease(&mut reader);
    let bytes = pinned.chunk(pinned.record().start).unwrap();
    store.shutdown().unwrap();
    assert!(matches!(store.create(), Err(Error::Closed)));
    terminal(&mut reader, Terminal::Shutdown);
    drop(store);
    drop(writer);
    drop(reader);
    assert_eq!(bytes, b"retained");
}

#[test]
fn releasing_scratch_reuses_capacity_without_recycling_logical_positions() {
    let (_dir, store, _) = store(4);
    let mut writer = store.create().unwrap();
    let first = writer.append(&vec![1; 4 * FRAME_BYTES]).unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let pinned = lease(&mut reader);
    writer.release_before(first.end).unwrap();
    assert_eq!(store.used_frames(), 4);
    drop(pinned);
    assert_eq!(store.used_frames(), 0);
    writer.release_before(first.end).unwrap();
    let next = writer.append(b"next").unwrap();
    assert_eq!(next.start.frame, 4);
    assert_eq!(next.sequence, 1);
    assert!(matches!(store.reader(writer.id(), 0), Err(Error::Gone)));
}

#[test]
fn partial_scratch_release_cannot_destroy_a_retained_record() {
    let (_dir, store, _) = store(4);
    let mut writer = store.create().unwrap();
    let record = writer.append(&vec![4; FRAME_BYTES * 2]).unwrap();
    let mut middle = record.start;
    middle.frame = 1;
    writer.release_before(middle).unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let read = lease(&mut reader);
    let mut length = 0;
    read.visit(|span| {
        assert!(span.iter().all(|b| *b == 4));
        length += span.len();
    })
    .unwrap();
    assert_eq!(length, FRAME_BYTES * 2);
}

#[test]
fn positions_from_another_pool_are_rejected() {
    let (_first_dir, first_store, _) = store(4);
    let mut first = first_store.create().unwrap();
    let position = first.append(b"old").unwrap().start;
    let (_second_dir, second_store, _) = store(4);
    let mut second = second_store.create().unwrap();
    second.append(b"new").unwrap();
    let mut reader = second_store.reader(second.id(), 0).unwrap();
    assert!(matches!(
        lease(&mut reader).chunk(position),
        Err(Error::InvalidPosition)
    ));
}

#[test]
fn one_mib_of_small_records_replays_with_default_metadata_budget() {
    let (_dir, store, _) = store((1 << 20) / FRAME_BYTES + 4);
    let mut writer = store.create().unwrap();
    for sequence in 0..16_384u32 {
        let payload = [sequence as u8; 64];
        let mut record = writer.begin_record(64, sequence % 7, sequence).unwrap();
        record.write(&payload).unwrap();
        record.commit().unwrap();
    }
    writer.finish(Terminal::Done);
    let mut reader = store.reader(writer.id(), 0).unwrap();
    for sequence in 0..16_384u32 {
        let read = lease(&mut reader);
        let record = read.record();
        assert_eq!(record.sequence, u64::from(sequence));
        assert_eq!((record.kind, record.correlation), (sequence % 7, sequence));
        let mut count = 0;
        read.visit(|bytes| {
            assert!(bytes.iter().all(|byte| *byte == sequence as u8));
            count += bytes.len();
        })
        .unwrap();
        assert_eq!(count, 64);
    }
    terminal(&mut reader, Terminal::Done);
}

#[test]
fn invalid_record_parameters_do_not_terminate_a_valid_prefix() {
    let (_dir, store, _) = store(8);
    let mut writer = store.create().unwrap();
    writer.append(b"prefix").unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    drop(lease(&mut reader));
    for length in [0, 4 * FRAME_BYTES + 1] {
        assert!(matches!(writer.begin_record(length, 0, 0), Err(Error::InvalidRecord)));
        assert!(matches!(reader.try_next(), Poll::Pending));
    }
    writer.append(b"suffix").unwrap();
    writer.finish(Terminal::Done);
    let read = lease(&mut reader);
    assert_eq!(read.chunk(read.record().start).unwrap(), b"suffix");
    let mut replay = store.reader(writer.id(), 0).unwrap();
    let read = lease(&mut replay);
    assert_eq!(read.chunk(read.record().start).unwrap(), b"prefix");
    terminal(&mut reader, Terminal::Done);
}
