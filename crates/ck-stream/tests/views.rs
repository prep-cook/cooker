use std::{ops::Range, sync::Arc, task::Poll, time::Duration};

use ck_stream::{Config, Error, FRAME_BYTES, Lease, ManualClock, Position, Read, Store};

fn store() -> (tempfile::TempDir, Store, Arc<ManualClock>) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(8 * FRAME_BYTES);
    config.max_event_bytes = 4 * FRAME_BYTES;
    config.header_slots = 8;
    config.workers = 1;
    let clock = Arc::new(ManualClock::default());
    let store = Store::with_clock(config, clock.clone()).unwrap();
    (dir, store, clock)
}

fn lease(reader: &mut ck_stream::Reader) -> Lease {
    match reader.try_next() {
        Poll::Ready(Some(Read::Record(lease))) => lease,
        _ => panic!("expected published record"),
    }
}

fn at(start: Position, offset: usize) -> Position {
    let byte = start.frame * FRAME_BYTES as u64 + u64::from(start.offset) + offset as u64;
    Position {
        generation: start.generation,
        frame: byte / FRAME_BYTES as u64,
        offset: (byte % FRAME_BYTES as u64) as u32,
    }
}

fn range(lease: &Lease, offsets: Range<usize>) -> Range<Position> {
    let start = lease.record().start;
    at(start, offsets.start)..at(start, offsets.end)
}

#[test]
fn a_span_measures_the_bytes_between_its_ends_across_frames() {
    let (_dir, store, _) = store();
    let mut writer = store.create().unwrap();
    writer.append(&vec![b'p'; FRAME_BYTES - 3]).unwrap();
    writer.append(&vec![b'v'; FRAME_BYTES]).unwrap();
    let mut reader = store.reader(writer.id(), 1).unwrap();
    let lease = lease(&mut reader);
    assert_ne!(lease.record().start.frame, lease.record().end.frame);
    assert_eq!(lease.span_len(range(&lease, 1..9)).unwrap(), 8);
    let whole = lease.record().start..lease.record().end;
    assert_eq!(lease.span_len(whole).unwrap(), FRAME_BYTES as u64);
}

#[test]
fn rejects_wrong_generation_noncanonical_overflowing_and_outside_positions() {
    let (_dir, store, _) = store();
    let mut writer = store.create().unwrap();
    writer.append(b"before").unwrap();
    writer.append(b"record").unwrap();
    writer.append(b"after").unwrap();
    let mut reader = store.reader(writer.id(), 1).unwrap();
    let lease = lease(&mut reader);
    let valid = lease.record().start..lease.record().end;
    let mut foreign = valid.start;
    foreign.generation += 1;
    let mut noncanonical = valid.start;
    noncanonical.offset = FRAME_BYTES as u32;
    let mut overflowing = valid.start;
    overflowing.frame = u64::MAX;
    let mut before = valid.start;
    before.offset -= 1;
    let after = at(valid.end, 1);
    let reversed = valid.end..valid.start;
    for invalid in [
        foreign..valid.end,
        valid.start..foreign,
        noncanonical..valid.end,
        valid.start..noncanonical,
        overflowing..overflowing,
        reversed,
        before..valid.end,
        valid.start..after,
        before..before,
        after..after,
    ] {
        assert!(matches!(lease.span_len(invalid), Err(Error::InvalidPosition)));
    }
    assert_eq!(lease.span_len(valid).unwrap(), 6);
    for position in [foreign, noncanonical, overflowing] {
        assert!(matches!(lease.chunk(position), Err(Error::InvalidPosition)));
    }
}

#[test]
fn empty_spans_at_start_interior_and_exclusive_frame_end_are_safe() {
    let (_dir, store, _) = store();
    let mut writer = store.create().unwrap();
    writer.append(&vec![b'x'; FRAME_BYTES]).unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let lease = lease(&mut reader);
    assert_eq!(lease.record().end.offset, 0);
    for position in [lease.record().start, at(lease.record().start, 3), lease.record().end] {
        assert_eq!(lease.span_len(position..position).unwrap(), 0);
    }
}

#[test]
fn invalidation_rejects_new_reads_including_empty_spans_but_preserves_borrows() {
    let (_dir, store, clock) = store();
    let mut writer = store.create().unwrap();
    writer.append(b"/pathVALUE").unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let lease = lease(&mut reader);
    drop(reader);
    let borrowed = lease.chunk(at(lease.record().start, 5)).unwrap();
    clock.advance(Duration::from_secs(3601));
    store.tick().unwrap();
    assert_eq!(borrowed, b"VALUE");
    let end = lease.record().end;
    assert!(matches!(lease.span_len(end..end), Err(Error::Gone)));
    assert!(matches!(lease.span_len(range(&lease, 0..1)), Err(Error::Gone)));
}

#[test]
fn lease_visits_check_invalidation_before_each_frame() {
    let (_dir, store, clock) = store();
    let mut writer = store.create().unwrap();
    writer.append(b"/pathVALUE").unwrap();
    writer.append(&vec![b'x'; FRAME_BYTES + 1]).unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let small = lease(&mut reader);
    let large = lease(&mut reader);
    drop(reader);
    let mut seen = Vec::new();
    small.visit(|chunk| seen.extend_from_slice(chunk)).unwrap();
    assert_eq!(seen, b"/pathVALUE");
    let mut calls = 0;
    let result = large.visit(|chunk| {
        calls += 1;
        assert_eq!(chunk, &[b'x'; FRAME_BYTES - 10]);
        clock.advance(Duration::from_secs(3601));
        store.tick().unwrap();
    });
    assert!(matches!(result, Err(Error::Gone)));
    assert_eq!(calls, 1);
    assert!(matches!(
        small.visit(|_| panic!("invalidated lease exposed bytes")),
        Err(Error::Gone)
    ));
}

#[test]
fn a_lease_keeps_its_bytes_after_other_owners_drop() {
    let (_dir, store, _) = store();
    let mut writer = store.create().unwrap();
    writer.append(b"/pathVALUE").unwrap();
    let mut reader = store.reader(writer.id(), 0).unwrap();
    let lease = lease(&mut reader);
    drop(reader);
    drop(writer);
    drop(store);
    assert_eq!(lease.chunk(lease.record().start).unwrap(), b"/pathVALUE");
}
