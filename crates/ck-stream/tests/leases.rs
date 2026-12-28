//! What eviction, limits and leases do to the pool's frames.

use ck_stream::{Config, Error, FRAME_BYTES, Lease, ManualClock, Read, Store, Terminal};
use std::{
    sync::{Arc, mpsc},
    task::Poll,
    thread,
    time::Duration,
};

fn open(frames: usize, slots: u32) -> (tempfile::TempDir, Store, Arc<ManualClock>) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::new(dir.path().join("pool"));
    config.pool_bytes = Some(frames * FRAME_BYTES);
    config.max_frames = Some(4);
    config.max_event_bytes = 4 * FRAME_BYTES;
    config.header_slots = slots;
    config.workers = 1;
    let clock = Arc::new(ManualClock::default());
    let store = Store::with_clock(config, clock.clone()).unwrap();
    (dir, store, clock)
}

fn lease(store: &Store, id: u64) -> Lease {
    match store.reader(id, 0).unwrap().try_next() {
        Poll::Ready(Some(Read::Record(lease))) => lease,
        _ => panic!("expected a record"),
    }
}

#[test]
fn a_stream_over_its_own_limit_fails_and_evicts_nothing() {
    let (_dir, store, _) = open(8, 8);
    let mut other = store.create().unwrap();
    other.append(&[1; FRAME_BYTES]).unwrap();
    let mut writer = store.create().unwrap();
    writer.append(&[2; 4 * FRAME_BYTES]).unwrap();
    assert!(matches!(writer.append(b"x"), Err(Error::StorageExhausted)));
    assert_eq!(store.used_frames(), 5);
    assert!(store.reader(other.id(), 0).is_ok());
}

#[test]
fn a_failed_reservation_rolls_back_and_keeps_a_leased_stream() {
    let (_dir, store, _) = open(4, 8);
    let mut held = store.create().unwrap();
    held.append(&[1; 2 * FRAME_BYTES]).unwrap();
    let pinned = lease(&store, held.id());
    let mut writer = store.create().unwrap();
    assert!(matches!(writer.append(&[2; 3 * FRAME_BYTES]), Err(Error::StoreFull)));
    assert_eq!(store.used_frames(), 2);
    assert!(pinned.chunk(pinned.record().start).is_ok());
}

#[test]
fn leased_frames_stay_used_until_the_last_lease_drops() {
    for end in ["release", "gone", "evict", "expire", "shutdown"] {
        let (_dir, mut store, clock) = open(4, 1);
        let mut writer = store.create().unwrap();
        let record = writer.append(&[1; FRAME_BYTES]).unwrap();
        let first = lease(&store, writer.id());
        let second = lease(&store, writer.id());
        match end {
            "release" => writer.release_before(record.end).unwrap(),
            "gone" => writer.finish(Terminal::Gone),
            // The only slot is taken, so admission evicts.
            "evict" => {
                writer.finish(Terminal::Done);
                drop(store.create().unwrap());
            }
            "expire" => {
                clock.advance(Duration::from_secs(3601));
                store.tick().unwrap();
            }
            _ => store.shutdown().unwrap(),
        }
        // A stream ended at shutdown keeps its records until its writer is gone too.
        drop(writer);
        assert_eq!(store.used_frames(), 1, "{end}");
        drop(first);
        assert_eq!(store.used_frames(), 1, "{end}");
        drop(second);
        assert_eq!(store.used_frames(), 0, "{end}");
    }
}

#[test]
fn a_stream_ended_gone_leaves_room_for_the_next() {
    let (_dir, store, _) = open(4, 1);
    for _ in 0..3 {
        let mut writer = store.create().unwrap();
        writer.append(b"record").unwrap();
        let held = lease(&store, writer.id());
        writer.finish(Terminal::Gone);
        // The lease outlives the stream without holding its slot.
        let mut next = store.create().unwrap();
        next.append(b"next").unwrap();
        drop(held);
    }
}

#[test]
fn reads_racing_eviction_release_every_frame_once() {
    let (done, finished) = mpsc::channel();
    let run = thread::spawn(move || {
        let (dir, mut store, clock) = open(8, 4);
        let mut writer = store.create().unwrap();
        writer.append(&[1; 2 * FRAME_BYTES]).unwrap();
        let id = writer.id();
        let held = lease(&store, id);
        drop(writer);
        let start = held.record().start;
        let first = held.chunk(start).unwrap();
        let second = held
            .chunk(ck_stream::Position {
                frame: start.frame + 1,
                ..start
            })
            .unwrap();
        // Fill the remaining slots with newer streams so admission evicts the leased one.
        clock.advance(Duration::from_secs(1));
        for byte in 2..=4u8 {
            let mut writer = store.create().unwrap();
            writer.append(&[byte; 2 * FRAME_BYTES]).unwrap();
        }
        drop(store.create().unwrap());
        assert!(matches!(store.reader(id, 0), Err(Error::Gone)));
        thread::scope(|scope| {
            for byte in 5..9u8 {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..200 {
                        let Ok(mut writer) = store.create() else { continue };
                        if writer.append(&[byte; 2 * FRAME_BYTES]).is_err() {
                            continue;
                        }
                        if let Ok(mut reader) = store.reader(writer.id(), 0)
                            && let Poll::Ready(Some(Read::Record(lease))) = reader.try_next()
                        {
                            let result = lease.visit(|chunk| assert!(chunk.iter().all(|&read| read == byte)));
                            assert!(matches!(result, Ok(()) | Err(Error::Gone)));
                        }
                    }
                });
            }
        });
        assert_eq!(first, &[1; FRAME_BYTES]);
        assert_eq!(second, &[1; FRAME_BYTES]);
        drop(held);
        store.shutdown().unwrap();
        assert_eq!(store.used_frames(), 0);
        drop((store, dir));
        done.send(()).unwrap();
    });
    assert_ne!(
        finished.recv_timeout(Duration::from_secs(10)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "read and eviction workers did not finish"
    );
    run.join().unwrap();
}
