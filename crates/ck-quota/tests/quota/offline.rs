use super::super::{MemoryStore, Ordering, Store, io, snapshot};
use ck_quota::{Update, initialize, update};

#[test]
fn update_saves_each_exact_balance_and_revision_once() {
    let store = MemoryStore::with(&[("demo", 10), ("other", 21)], 1);
    for (change, expected, revision) in [
        (Update::TopUp(7), 17, 2),
        (Update::TopUp(0), 17, 3),
        (Update::Reset(3), 3, 4),
        (Update::Reset(3), 3, 5),
        (Update::Reset(0), 0, 6),
    ] {
        update(store.as_ref(), "demo", change).unwrap();
        assert_eq!(
            store.load().unwrap(),
            Some(snapshot(&[("demo", expected), ("other", 21)], revision))
        );
        assert_eq!(store.entered.load(Ordering::SeqCst) as u64, revision - 1);
    }
}

#[test]
fn update_rejects_missing_and_invalid_images_without_saving() {
    let absent = MemoryStore::default();
    let missing = MemoryStore::with(&[("other", 21)], 1);
    for change in [Update::TopUp(7), Update::Reset(3)] {
        for store in [&absent, missing.as_ref()] {
            assert_eq!(
                update(store, "demo", change).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            assert_eq!(store.entered.load(Ordering::SeqCst), 0);
        }
    }
    let unsupported = MemoryStore::with(&[("demo", 10)], 1);
    unsupported.saved.lock().unwrap().as_mut().unwrap().format = ck_quota::FORMAT + 1;
    let corrupt = MemoryStore::with(&[("demo", 10)], 1);
    *corrupt.load_error.lock().unwrap() = Some(io::ErrorKind::InvalidData);
    for store in [unsupported, corrupt] {
        assert_eq!(
            update(store.as_ref(), "demo", Update::Reset(3)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(store.entered.load(Ordering::SeqCst), 0);
    }
    initialize(&absent, "demo", 10).unwrap();
    assert_eq!(
        initialize(&absent, "demo", 3).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(absent.entered.load(Ordering::SeqCst), 1);
    assert_eq!(absent.load().unwrap(), Some(snapshot(&[("demo", 10)], 1)));
}

#[test]
fn update_rejects_balance_and_revision_overflow_without_saving() {
    for (balance, revision, change, error) in [
        (u64::MAX, 1, Update::TopUp(1), "balance exhausted"),
        (10, u64::MAX, Update::TopUp(1), "revision exhausted"),
        (10, u64::MAX, Update::Reset(3), "revision exhausted"),
    ] {
        let store = MemoryStore::with(&[("demo", balance)], revision);
        assert!(
            update(store.as_ref(), "demo", change)
                .unwrap_err()
                .to_string()
                .contains(error)
        );
        assert_eq!(store.entered.load(Ordering::SeqCst), 0);
        assert_eq!(store.load().unwrap(), Some(snapshot(&[("demo", balance)], revision)));
    }
}

#[test]
fn update_does_not_acknowledge_or_retry_a_failed_save() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    *store.failures_left.lock().unwrap() = 1;
    assert_eq!(
        update(store.as_ref(), "demo", Update::TopUp(7))
            .unwrap_err()
            .to_string(),
        "injected save failure"
    );
    assert_eq!(store.entered.load(Ordering::SeqCst), 1);
    assert_eq!(store.load().unwrap(), Some(snapshot(&[("demo", 10)], 1)));
}
