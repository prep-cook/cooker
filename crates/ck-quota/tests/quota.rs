//! ck-quota behaviour (slice-1-plan §5.2; specs/layered-key-admission).

use ck_quota::{
    Charge, Clock, FORMAT, Quota, Record, Refusal, SettleError, Snapshot, Store, TokioClock, Usage, Writer,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// An in-memory [`Store`] whose saves can be held at a gate or made to fail.
#[derive(Default)]
struct MemoryStore {
    saved: Mutex<Option<Snapshot>>,
    load_error: Mutex<Option<io::ErrorKind>>,
    failures_left: Mutex<usize>,
    fail_always: Mutex<bool>,
    gate: Mutex<bool>,
    opened: Condvar,
    saves: AtomicUsize,
    entered: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl MemoryStore {
    fn with(records: &[(&str, u64)], revision: u64) -> Arc<MemoryStore> {
        let store = MemoryStore::default();
        *store.saved.lock().unwrap() = Some(snapshot(records, revision));
        Arc::new(store)
    }

    fn hold(&self) {
        *self.gate.lock().unwrap() = true;
    }

    fn release(&self) {
        *self.gate.lock().unwrap() = false;
        self.opened.notify_all();
    }

    fn fail(&self, always: bool) {
        *self.fail_always.lock().unwrap() = always;
    }

    fn saved_remaining(&self, record: &str) -> Option<u64> {
        let saved = self.saved.lock().unwrap();
        saved.as_ref().and_then(|s| s.records.get(record)).map(|r| r.remaining)
    }
}

impl Store for MemoryStore {
    fn load(&self) -> io::Result<Option<Snapshot>> {
        if let Some(kind) = *self.load_error.lock().unwrap() {
            return Err(io::Error::new(kind, "injected load failure"));
        }
        Ok(self.saved.lock().unwrap().clone())
    }

    fn save(&self, snapshot: &Snapshot) -> io::Result<()> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let mut gate = self.gate.lock().unwrap();
        while *gate {
            gate = self.opened.wait(gate).unwrap();
        }
        drop(gate);
        let fail = *self.fail_always.lock().unwrap() || {
            let mut left = self.failures_left.lock().unwrap();
            let fail = *left > 0;
            *left = left.saturating_sub(1);
            fail
        };
        let result = if fail {
            Err(io::Error::other("injected save failure"))
        } else {
            *self.saved.lock().unwrap() = Some(snapshot.clone());
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

/// Returns at once and records each requested delay.
#[derive(Default)]
struct RecordingClock(Mutex<Vec<Duration>>);

impl Clock for RecordingClock {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.lock().unwrap().push(duration);
        Box::pin(async { tokio::task::yield_now().await })
    }
}

/// Never wakes: a retry waits until shutdown cancels it.
struct PendingClock;

impl Clock for PendingClock {
    fn sleep(&self, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
}

fn snapshot(records: &[(&str, u64)], revision: u64) -> Snapshot {
    Snapshot {
        format: FORMAT,
        revision,
        records: records
            .iter()
            .map(|&(r, remaining)| (r.to_owned(), Record { remaining }))
            .collect::<BTreeMap<_, _>>(),
    }
}

fn total(n: u64) -> Usage {
    Usage {
        total: Some(n),
        input: None,
        output: None,
    }
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..2000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn started(store: &Arc<MemoryStore>) -> (Quota, Writer) {
    ck_quota::start(store.clone(), Arc::new(TokioClock)).await.unwrap()
}

fn settle(quota: &Quota, record: &str, usage: Option<Usage>) -> u64 {
    let mut scope = quota.admit(record).unwrap().scope();
    if let Some(usage) = usage {
        scope.observe(usage);
    }
    quota.settle(&mut scope).unwrap().remaining
}

#[test]
fn the_charge_is_the_total_else_input_plus_output_else_unreported() {
    assert_eq!(Charge::of(Some(total(7))), Charge::Reported(7));
    assert_eq!(
        Charge::of(Some(Usage {
            total: None,
            input: Some(4),
            output: Some(3)
        })),
        Charge::Reported(7)
    );
    assert_eq!(
        Charge::of(Some(Usage {
            total: Some(7),
            input: Some(4),
            output: Some(3)
        })),
        Charge::Reported(7)
    );
    assert_eq!(Charge::of(Some(Usage::default())), Charge::Unreported);
    assert_eq!(Charge::of(None), Charge::Unreported);
    assert_eq!(Charge::Unreported.tokens(), 0);
    assert_eq!(Charge::Reported(7).tokens(), 7);
}

#[tokio::test]
async fn missing_usage_charges_nothing_and_is_marked_unreported() {
    let store = MemoryStore::with(&[("demo", 100)], 1);
    let (quota, _writer) = started(&store).await;
    let mut scope = quota.admit("demo").unwrap().scope();
    let settled = quota.settle(&mut scope).unwrap();
    assert_eq!((settled.charge, settled.remaining), (Charge::Unreported, 100));
}

#[tokio::test]
async fn a_scope_settles_once() {
    let store = MemoryStore::with(&[("demo", 100)], 1);
    let (quota, _writer) = started(&store).await;
    let mut scope = quota.admit("demo").unwrap().scope();
    scope.observe(total(7));
    assert_eq!(quota.settle(&mut scope).unwrap().remaining, 93);
    assert_eq!(quota.settle(&mut scope), Err(SettleError::AlreadySettled));
    assert_eq!(quota.balance("demo"), Some(93));
}

#[tokio::test]
async fn cumulative_snapshots_charge_only_the_last() {
    let store = MemoryStore::with(&[("demo", 100)], 1);
    let (quota, _writer) = started(&store).await;
    let mut scope = quota.admit("demo").unwrap().scope();
    scope.observe(total(4));
    scope.observe(total(7));
    assert_eq!(quota.settle(&mut scope).unwrap().charge, Charge::Reported(7));
    assert_eq!(quota.balance("demo"), Some(93));
}

#[tokio::test]
async fn admitted_requests_overspend_to_zero_then_admission_refuses() {
    let store = MemoryStore::with(&[("demo", 5)], 1);
    let (quota, _writer) = started(&store).await;
    let mut first = quota.admit("demo").unwrap().scope();
    let mut second = quota.admit("demo").unwrap().scope();
    first.observe(total(8));
    second.observe(total(3));
    let a = quota.settle(&mut first).unwrap();
    let b = quota.settle(&mut second).unwrap();
    assert_eq!((a.charge, b.charge), (Charge::Reported(8), Charge::Reported(3)));
    assert_eq!(b.remaining, 0);
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::Exhausted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_settlement_loses_no_update_and_never_underflows() {
    for (balance, expected) in [(20_000u64, 4_000u64), (10_000, 0)] {
        let store = MemoryStore::with(&[("demo", balance)], 1);
        let (quota, _writer) = started(&store).await;
        let scopes: Vec<Vec<_>> = (0..16)
            .map(|_| (0..1000).map(|_| quota.admit("demo").unwrap().scope()).collect())
            .collect();
        let threads: Vec<_> = scopes
            .into_iter()
            .map(|mut scopes| {
                let quota = quota.clone();
                std::thread::spawn(move || {
                    for scope in &mut scopes {
                        scope.observe(total(1));
                        quota.settle(scope).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(quota.balance("demo"), Some(expected), "start {balance}");
    }
}

#[tokio::test]
async fn admission_needs_an_initialized_record() {
    let store = Arc::new(MemoryStore::default());
    let (quota, _writer) = started(&store).await;
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::NotInitialized);
    let store = MemoryStore::with(&[("other", 10)], 3);
    let (quota, _writer) = started(&store).await;
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::NotInitialized);
    assert_eq!(quota.balance("other"), Some(10));
}

#[tokio::test]
async fn a_save_runs_in_the_background_and_advances_the_saved_revision() {
    let store = MemoryStore::with(&[("demo", 100)], 4);
    let (quota, _writer) = started(&store).await;
    assert_eq!((quota.revisions().live, quota.revisions().saved), (4, 4));
    assert_eq!(settle(&quota, "demo", Some(total(7))), 93);
    assert_eq!(quota.revisions().live, 5);
    eventually("the save", || quota.revisions().saved == 5).await;
    assert_eq!(store.saved_remaining("demo"), Some(93));
    assert_eq!(store.saved.lock().unwrap().as_ref().unwrap().revision, 5);
}

#[tokio::test]
async fn admission_and_settlement_do_not_wait_for_a_blocked_save() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    let (quota, _writer) = started(&store).await;
    store.hold();
    assert_eq!(settle(&quota, "demo", Some(total(3))), 7);
    eventually("the save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    let scope = quota
        .admit("demo")
        .expect("admission reads memory while the save is held");
    assert_eq!(scope.record(), "demo");
    assert_eq!(quota.balance("demo"), Some(7));
    assert_eq!(quota.revisions().saved, 1);
    store.release();
    eventually("the save", || quota.revisions().saved == 2).await;
}

#[tokio::test]
async fn an_older_save_finishing_never_restores_memory() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    let (quota, _writer) = started(&store).await;
    store.hold();
    assert_eq!(settle(&quota, "demo", Some(total(3))), 7);
    eventually("the first save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    assert_eq!(settle(&quota, "demo", Some(total(3))), 4);
    store.release();
    eventually("both images saved", || quota.revisions().saved == 3).await;
    assert_eq!(quota.balance("demo"), Some(4));
    assert_eq!(store.saved_remaining("demo"), Some(4));
}

#[tokio::test]
async fn debits_during_a_save_coalesce_into_one_follow_up_save() {
    let store = MemoryStore::with(&[("demo", 100)], 1);
    let (quota, _writer) = started(&store).await;
    store.hold();
    settle(&quota, "demo", Some(total(1)));
    eventually("the first save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    for _ in 0..5 {
        settle(&quota, "demo", Some(total(1)));
    }
    store.release();
    eventually("the latest image saved", || quota.revisions().saved == 7).await;
    assert_eq!(store.saves.load(Ordering::SeqCst), 2);
    assert_eq!(store.saved_remaining("demo"), Some(94));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_save_runs_at_a_time() {
    let store = MemoryStore::with(&[("demo", 1_000_000)], 1);
    let (quota, _writer) = started(&store).await;
    for _ in 0..2000 {
        settle(&quota, "demo", Some(total(1)));
        tokio::task::yield_now().await;
    }
    eventually("the latest image saved", || {
        quota.revisions().saved == quota.revisions().live
    })
    .await;
    assert_eq!(store.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(store.saved_remaining("demo"), Some(998_000));
}

#[tokio::test]
async fn a_failed_save_pauses_admission_until_a_retry_succeeds() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    let clock = Arc::new(RecordingClock::default());
    let (quota, _writer) = ck_quota::start(store.clone(), clock.clone()).await.unwrap();
    let mut running = quota.admit("demo").unwrap().scope();
    store.fail(true);
    settle(&quota, "demo", Some(total(2)));
    eventually("the fault", || quota.fault().is_some()).await;
    assert_eq!(
        quota.admit("demo").unwrap_err(),
        Refusal::StorageUnavailable,
        "not insufficient balance"
    );
    running.observe(total(3));
    assert_eq!(
        quota.settle(&mut running).unwrap().remaining,
        5,
        "admitted requests still settle"
    );
    store.fail(false);
    eventually("recovery", || quota.fault().is_none()).await;
    assert_eq!(quota.revisions().saved, quota.revisions().live);
    assert_eq!(
        store.saved_remaining("demo"),
        Some(5),
        "the recovered save holds every debit"
    );
    quota.admit("demo").expect("admission reopens after recovery");
}

#[tokio::test]
async fn retries_back_off_from_one_to_thirty_seconds_without_sleeping() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    *store.failures_left.lock().unwrap() = 7;
    let clock = Arc::new(RecordingClock::default());
    let (quota, _writer) = ck_quota::start(store.clone(), clock.clone()).await.unwrap();
    settle(&quota, "demo", Some(total(1)));
    eventually("recovery", || quota.revisions().saved == 2).await;
    let secs: Vec<u64> = clock.0.lock().unwrap().iter().map(Duration::as_secs).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
    assert!(quota.fault().is_none());
}

#[tokio::test]
async fn shutdown_cancels_a_waiting_retry_and_reports_the_unsaved_image() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    let (quota, writer) = ck_quota::start(store.clone(), Arc::new(PendingClock)).await.unwrap();
    store.fail(true);
    settle(&quota, "demo", Some(total(1)));
    eventually("the fault", || quota.fault().is_some()).await;
    let unsaved = tokio::time::timeout(Duration::from_secs(5), writer.shutdown())
        .await
        .expect("a waiting retry does not hold up shutdown")
        .expect_err("the image is not durable");
    assert_eq!((unsaved.revisions.live, unsaved.revisions.saved), (2, 1));
    assert!(unsaved.error.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_the_running_save_and_saves_the_latest_image() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    let (quota, writer) = started(&store).await;
    store.hold();
    settle(&quota, "demo", Some(total(3)));
    eventually("the save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    settle(&quota, "demo", Some(total(3)));
    let shutdown = tokio::spawn(writer.shutdown());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!shutdown.is_finished(), "shutdown waits for the running save");
    store.release();
    shutdown.await.unwrap().expect("the latest image is saved");
    assert_eq!(store.saved_remaining("demo"), Some(4));
    assert_eq!(quota.revisions().saved, 3);
}

#[tokio::test]
async fn an_image_that_does_not_load_never_starts_as_fresh_or_full() {
    for kind in [io::ErrorKind::InvalidData, io::ErrorKind::PermissionDenied] {
        let store = MemoryStore::with(&[("demo", 10)], 1);
        *store.load_error.lock().unwrap() = Some(kind);
        let error = ck_quota::start(store.clone(), Arc::new(TokioClock))
            .await
            .err()
            .expect("refused");
        assert_eq!(error.kind(), kind);
    }
    let store = MemoryStore::with(&[("demo", 10)], 1);
    store.saved.lock().unwrap().as_mut().unwrap().format = FORMAT + 1;
    let error = ck_quota::start(store.clone(), Arc::new(TokioClock))
        .await
        .err()
        .expect("unknown format");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn a_restart_restores_the_saved_balance_and_revision() {
    let store = MemoryStore::with(&[("demo", 10)], 1);
    let (quota, writer) = started(&store).await;
    settle(&quota, "demo", Some(total(6)));
    writer.shutdown().await.unwrap();
    let (quota, _writer) = started(&store).await;
    assert_eq!(quota.balance("demo"), Some(4));
    assert_eq!(quota.revisions().live, 2);
    assert_eq!(quota.revisions().saved, 2);
}

#[test]
fn initialize_creates_a_record_once_and_never_replaces_an_unloadable_image() {
    let store = MemoryStore::default();
    ck_quota::initialize(&store, "demo", 100).unwrap();
    assert_eq!(store.saved_remaining("demo"), Some(100));
    assert_eq!(store.saved.lock().unwrap().as_ref().unwrap().revision, 1);
    assert_eq!(
        ck_quota::initialize(&store, "demo", 5).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(store.saved_remaining("demo"), Some(100));
    ck_quota::initialize(&store, "other", 7).unwrap();
    assert_eq!(store.saved_remaining("demo"), Some(100));
    assert_eq!(store.saved.lock().unwrap().as_ref().unwrap().revision, 2);
    *store.load_error.lock().unwrap() = Some(io::ErrorKind::InvalidData);
    assert_eq!(
        ck_quota::initialize(&store, "third", 1).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(store.saves.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_saved_revision_at_the_limit_admits_nothing() {
    let store = MemoryStore::with(&[("demo", 10)], u64::MAX);
    let (quota, writer) = started(&store).await;
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::StorageUnavailable);
    assert_eq!(quota.balance("demo"), Some(10));
    writer.shutdown().await.expect("nothing changed, so nothing is unsaved");
    assert_eq!(store.saved_remaining("demo"), Some(10));
}

#[tokio::test]
async fn the_last_revision_is_used_and_a_further_debit_is_refused_before_any_change() {
    let store = MemoryStore::with(&[("demo", 10)], u64::MAX - 1);
    let (quota, writer) = started(&store).await;
    let mut early = quota.admit("demo").unwrap().scope();
    let mut late = quota.admit("demo").unwrap().scope();
    early.observe(total(3));
    assert_eq!(quota.settle(&mut early).unwrap().remaining, 7);
    assert_eq!(quota.revisions().live, u64::MAX);
    eventually("the last revision saved", || quota.revisions().saved == u64::MAX).await;
    assert_eq!(store.saved_remaining("demo"), Some(7));
    late.observe(total(3));
    assert_eq!(quota.settle(&mut late), Err(SettleError::RevisionExhausted));
    assert_eq!(quota.balance("demo"), Some(7), "the balance is not changed");
    assert_eq!(quota.revisions().live, u64::MAX, "the revision does not wrap");
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::StorageUnavailable);
    let unsaved = writer
        .shutdown()
        .await
        .expect_err("an unrecorded debit is never reported as saved");
    assert!(unsaved.error.is_some());
    assert_eq!(store.saved_remaining("demo"), Some(7));
}

#[test]
fn initialize_never_wraps_the_revision() {
    let store = MemoryStore::with(&[("demo", 10)], u64::MAX);
    assert!(ck_quota::initialize(&*store, "other", 5).is_err());
    assert_eq!(store.saves.load(Ordering::SeqCst), 0);
    assert_eq!(store.saved.lock().unwrap().as_ref().unwrap().revision, u64::MAX);
    let store = MemoryStore::with(&[("demo", 10)], u64::MAX - 1);
    ck_quota::initialize(&*store, "other", 5).unwrap();
    assert_eq!(store.saved.lock().unwrap().as_ref().unwrap().revision, u64::MAX);
}

// Slice-2 plan §5.2: an admitted request mints one scope per attempt through its Admission.

#[tokio::test]
async fn admitted_request_mints_attempt_scopes_after_exhaustion() {
    let store = MemoryStore::with(&[("demo", 1)], 1);
    let (quota, _writer) = started(&store).await;
    let admission = quota.admit("demo").unwrap();
    let mut failed = admission.scope();
    failed.observe(total(3));
    assert_eq!(quota.settle(&mut failed).unwrap().remaining, 0);
    let mut fallback = admission.scope();
    fallback.observe(total(7));
    let settled = quota.settle(&mut fallback).expect("an admitted request keeps settling");
    assert_eq!(settled.charge, Charge::Reported(7));
    assert_eq!(settled.remaining, 0);
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::Exhausted);
}

#[tokio::test]
async fn storage_fault_after_admission_still_mints_and_settles() {
    let store = MemoryStore::with(&[("demo", 100)], 1);
    let clock = Arc::new(PendingClock);
    let (quota, _writer) = ck_quota::start(store.clone(), clock).await.unwrap();
    let admission = quota.admit("demo").unwrap();
    store.fail(true);
    settle(&quota, "demo", Some(total(3)));
    eventually("the fault", || quota.fault().is_some()).await;
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::StorageUnavailable);
    let mut fallback = admission.scope();
    fallback.observe(total(7));
    assert_eq!(quota.settle(&mut fallback).unwrap().remaining, 90);
}

#[tokio::test]
async fn each_attempt_scope_settles_once() {
    let store = MemoryStore::with(&[("demo", 100)], 1);
    let (quota, _writer) = started(&store).await;
    let admission = quota.admit("demo").unwrap();
    let (mut first, mut second) = (admission.scope(), admission.scope());
    first.observe(total(3));
    second.observe(total(7));
    assert_eq!(quota.settle(&mut first).unwrap().remaining, 97);
    assert_eq!(quota.settle(&mut first), Err(SettleError::AlreadySettled));
    assert_eq!(quota.settle(&mut second).unwrap().remaining, 90);
    assert_eq!(quota.settle(&mut second), Err(SettleError::AlreadySettled));
    assert_eq!(quota.balance("demo"), Some(90));
}

mod quota {
    pub(super) mod offline;
}
