//! ck-quota behaviour.

use chrono::NaiveDate;
use ck_quota::{
    AlreadySettled, Charge, Clock, Image, Limit, Quota, Record, Refusal, Reset, Store, TokioClock, Usage, Writer,
};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// An in-memory [`Store`] whose saves can be held at a gate or made to fail.
#[derive(Default)]
struct MemoryStore {
    saved: Mutex<Image>,
    load_error: Mutex<Option<io::ErrorKind>>,
    failures_left: Mutex<usize>,
    fail_always: Mutex<bool>,
    gate: Mutex<bool>,
    opened: Condvar,
    /// Saves that found the gate closed.
    stopped_at_gate: AtomicUsize,
    saves: AtomicUsize,
    entered: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl MemoryStore {
    fn with(records: &[(&str, u64)]) -> Arc<MemoryStore> {
        let store = MemoryStore::default();
        let record = |used| Record {
            used,
            reset: Reset::Never,
            since: None,
        };
        *store.saved.lock().unwrap() = (records.iter())
            .map(|&(id, used)| (id.to_owned(), record(used)))
            .collect();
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

    fn saved_use(&self, id: &str) -> Option<u64> {
        self.saved.lock().unwrap().get(id).map(|record| record.used)
    }
}

impl Store for MemoryStore {
    fn load(&self) -> io::Result<Image> {
        if let Some(kind) = *self.load_error.lock().unwrap() {
            return Err(io::Error::new(kind, "injected load failure"));
        }
        Ok(self.saved.lock().unwrap().clone())
    }

    fn save(&self, image: &Image) -> io::Result<()> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let gate = self.gate.lock().unwrap();
        if *gate {
            self.stopped_at_gate.fetch_add(1, Ordering::SeqCst);
        }
        // Opens by itself in the end: a failed test's runtime waits for this thread.
        let ten_seconds = Duration::from_secs(10);
        let waited = self.opened.wait_timeout_while(gate, ten_seconds, |closed| *closed);
        drop(waited.unwrap());
        let fail = *self.fail_always.lock().unwrap() || {
            let mut left = self.failures_left.lock().unwrap();
            let fail = *left > 0;
            *left = left.saturating_sub(1);
            fail
        };
        let result = if fail {
            Err(io::Error::other("injected save failure"))
        } else {
            *self.saved.lock().unwrap() = image.clone();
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
    fn today(&self) -> NaiveDate {
        TokioClock.today()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.lock().unwrap().push(duration);
        Box::pin(async { tokio::task::yield_now().await })
    }
}

/// Never wakes: a retry waits until shutdown cancels it.
struct PendingClock;

impl Clock for PendingClock {
    fn today(&self) -> NaiveDate {
        TokioClock.today()
    }

    fn sleep(&self, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
}

/// A calendar the test turns.
struct Calendar(Mutex<NaiveDate>);

impl Calendar {
    fn at(day: &str) -> Arc<Calendar> {
        Arc::new(Calendar(Mutex::new(day.parse().unwrap())))
    }

    fn turn(&self, day: &str) {
        *self.0.lock().unwrap() = day.parse().unwrap();
    }
}

impl Clock for Calendar {
    fn today(&self) -> NaiveDate {
        *self.0.lock().unwrap()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        TokioClock.sleep(duration)
    }
}

fn limit(tokens: u64, reset: Reset) -> Limit {
    Limit { tokens, reset }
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

/// The ledger of `store` with a limit of `tokens` on the key `demo` that never resets. Its
/// writer's waits end at once.
async fn started(store: &Arc<MemoryStore>, tokens: u64) -> (Quota, Writer) {
    started_with(store, tokens, Arc::new(RecordingClock::default())).await
}

async fn started_with(store: &Arc<MemoryStore>, tokens: u64, clock: Arc<dyn Clock>) -> (Quota, Writer) {
    let (quota, writer) = ck_quota::start(store.clone(), clock).await.unwrap();
    quota.configure([("demo".to_owned(), limit(tokens, Reset::Never))]);
    (quota, writer)
}

fn admit(quota: &Quota) -> ck_quota::Admission {
    quota.admit("demo").unwrap().expect("a limited key")
}

fn used(quota: &Quota) -> u64 {
    quota.standing("demo").expect("a limited key").used
}

/// Settles one admitted attempt and returns the count after it.
fn settle(quota: &Quota, usage: Usage) -> u64 {
    let mut scope = admit(quota).scope();
    scope.observe(usage);
    quota.settle(&mut scope).unwrap().used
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
    let (quota, _writer) = started(&MemoryStore::with(&[("demo", 5)]), 100).await;
    let settled = quota.settle(&mut admit(&quota).scope()).unwrap();
    assert_eq!((settled.charge, settled.used), (Charge::Unreported, 5));
    assert_eq!(quota.revisions().live, 0, "nothing to save");
}

#[tokio::test]
async fn cumulative_snapshots_charge_only_the_last() {
    let (quota, _writer) = started(&Arc::default(), 100).await;
    let mut scope = admit(&quota).scope();
    scope.observe(total(4));
    scope.observe(total(7));
    assert_eq!(quota.settle(&mut scope).unwrap().charge, Charge::Reported(7));
    assert_eq!(used(&quota), 7);
}

#[tokio::test]
async fn a_key_is_admitted_below_its_limit_and_refused_at_it() {
    let (quota, _writer) = started(&Arc::default(), 10).await;
    assert_eq!(settle(&quota, total(9)), 9);
    assert_eq!(settle(&quota, total(1)), 10);
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::Exhausted);
    assert!(quota.standing("demo").unwrap().reached());
}

#[tokio::test]
async fn admitted_requests_pass_the_limit_then_admission_refuses() {
    let (quota, _writer) = started(&Arc::default(), 5).await;
    let mut first = admit(&quota).scope();
    let mut second = admit(&quota).scope();
    first.observe(total(8));
    second.observe(total(3));
    assert_eq!(quota.settle(&mut first).unwrap().used, 8);
    assert_eq!(quota.settle(&mut second).unwrap().used, 11);
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::Exhausted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_settlement_loses_no_update() {
    let (quota, _writer) = started(&Arc::default(), 10_000).await;
    let scopes: Vec<Vec<_>> = (0..16)
        .map(|_| (0..1000).map(|_| admit(&quota).scope()).collect())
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
    assert_eq!(used(&quota), 16_000);
}

#[tokio::test]
async fn a_count_never_wraps() {
    let (quota, _writer) = started(&Arc::default(), u64::MAX).await;
    let mut late = admit(&quota).scope();
    settle(&quota, total(u64::MAX));
    late.observe(total(2));
    assert_eq!(quota.settle(&mut late).unwrap().used, u64::MAX);
}

#[tokio::test]
async fn a_key_without_a_limit_is_not_counted_and_does_not_need_the_store() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started_with(&store, 100, Arc::new(PendingClock)).await;
    store.fail(true);
    settle(&quota, total(1));
    eventually("the fault", || quota.fault().is_some()).await;
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::StorageUnavailable);
    assert!(quota.admit("other").unwrap().is_none());
    assert_eq!(quota.standing("other"), None);
}

#[tokio::test]
async fn a_save_runs_in_the_background_and_advances_the_saved_revision() {
    let store = MemoryStore::with(&[("demo", 1)]);
    let (quota, _writer) = started(&store, 100).await;
    assert_eq!((quota.revisions().live, quota.revisions().saved), (0, 0));
    assert_eq!(settle(&quota, total(7)), 8);
    assert_eq!(quota.revisions().live, 1);
    eventually("the save", || quota.revisions().saved == 1).await;
    assert_eq!(store.saved_use("demo"), Some(8));
}

#[tokio::test]
async fn admission_and_settlement_do_not_wait_for_a_blocked_save() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started(&store, 2_000_000).await;
    store.hold();
    assert_eq!(settle(&quota, total(3)), 3);
    eventually("the save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    let admission = admit(&quota);
    assert_eq!(admission.record(), "demo");
    assert_eq!(used(&quota), 3);
    assert_eq!(quota.revisions().saved, 0);
    store.release();
    eventually("the save", || quota.revisions().saved == 1).await;
}

#[tokio::test]
async fn an_older_save_finishing_never_restores_memory() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started(&store, 2_000_000).await;
    store.hold();
    assert_eq!(settle(&quota, total(3)), 3);
    eventually("the first save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    assert_eq!(settle(&quota, total(3)), 6);
    store.release();
    eventually("both images saved", || quota.revisions().saved == 2).await;
    assert_eq!(used(&quota), 6);
    assert_eq!(store.saved_use("demo"), Some(6));
}

#[tokio::test]
async fn charges_during_a_save_coalesce_into_one_follow_up_save() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started(&store, 2_000_000).await;
    store.hold();
    settle(&quota, total(1));
    eventually("the first save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    for _ in 0..5 {
        settle(&quota, total(1));
    }
    store.release();
    eventually("the latest image saved", || quota.revisions().saved == 6).await;
    assert_eq!(store.saves.load(Ordering::SeqCst), 2);
    assert_eq!(store.saved_use("demo"), Some(6));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_save_runs_at_a_time() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started(&store, 2_000_000).await;
    for _ in 0..2000 {
        settle(&quota, total(1));
        tokio::task::yield_now().await;
    }
    eventually("the latest image saved", || {
        quota.revisions().saved == quota.revisions().live
    })
    .await;
    assert_eq!(store.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(store.saved_use("demo"), Some(2_000));
}

#[tokio::test]
async fn a_failed_save_pauses_admission_until_a_retry_succeeds() {
    let store = MemoryStore::with(&[]);
    let clock = Arc::new(RecordingClock::default());
    let (quota, _writer) = started_with(&store, 1_000, clock.clone()).await;
    let mut running = admit(&quota).scope();
    store.fail(true);
    settle(&quota, total(2));
    eventually("the fault", || quota.fault().is_some()).await;
    assert_eq!(
        quota.admit("demo").unwrap_err(),
        Refusal::StorageUnavailable,
        "not a reached limit"
    );
    running.observe(total(3));
    assert_eq!(
        quota.settle(&mut running).unwrap().used,
        5,
        "admitted requests still settle"
    );
    store.fail(false);
    eventually("recovery", || {
        quota.fault().is_none() && quota.revisions().saved == quota.revisions().live
    })
    .await;
    assert_eq!(
        store.saved_use("demo"),
        Some(5),
        "the recovered save holds every charge"
    );
    admit(&quota);
}

#[tokio::test]
async fn retries_back_off_from_one_to_thirty_seconds_without_sleeping() {
    let store = MemoryStore::with(&[]);
    *store.failures_left.lock().unwrap() = 7;
    let clock = Arc::new(RecordingClock::default());
    let (quota, _writer) = started_with(&store, 1_000, clock.clone()).await;
    settle(&quota, total(1));
    eventually("recovery", || quota.revisions().saved == 1).await;
    let secs: Vec<u64> = clock.0.lock().unwrap().iter().map(Duration::as_secs).collect();
    // The wait after the save that succeeded may follow.
    assert_eq!(secs[..7], [1, 2, 4, 8, 16, 30, 30]);
    assert!(quota.fault().is_none());
}

#[tokio::test]
async fn shutdown_cancels_a_waiting_retry_and_reports_the_unsaved_image() {
    let store = MemoryStore::with(&[]);
    let (quota, writer) = started_with(&store, 1_000, Arc::new(PendingClock)).await;
    store.fail(true);
    settle(&quota, total(1));
    eventually("the fault", || quota.fault().is_some()).await;
    let unsaved = tokio::time::timeout(Duration::from_secs(5), writer.shutdown())
        .await
        .expect("a waiting retry does not hold up shutdown")
        .expect_err("the image is not durable");
    assert_eq!((unsaved.revisions.live, unsaved.revisions.saved), (1, 0));
    assert!(unsaved.error.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_the_running_save_and_saves_the_latest_image() {
    let store = MemoryStore::with(&[]);
    let (quota, writer) = started(&store, 2_000_000).await;
    store.hold();
    settle(&quota, total(3));
    eventually("the save to start", || store.entered.load(Ordering::SeqCst) == 1).await;
    settle(&quota, total(3));
    let shutdown = tokio::spawn(writer.shutdown());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!shutdown.is_finished(), "shutdown waits for the running save");
    store.release();
    shutdown.await.unwrap().expect("the latest image is saved");
    assert_eq!(store.saved_use("demo"), Some(6));
    assert_eq!(quota.revisions().saved, 2);
}

#[tokio::test]
async fn an_image_that_does_not_load_never_starts_as_fresh() {
    for kind in [io::ErrorKind::InvalidData, io::ErrorKind::PermissionDenied] {
        let store = MemoryStore::with(&[("demo", 10)]);
        *store.load_error.lock().unwrap() = Some(kind);
        let refused = ck_quota::start(store, Arc::new(TokioClock)).await;
        assert_eq!(refused.err().expect("refused").kind(), kind);
    }
}

#[tokio::test]
async fn a_restart_keeps_the_count_of_its_period() {
    let store = MemoryStore::with(&[]);
    let day = || [("demo".to_owned(), limit(10, Reset::Day))];
    let (quota, writer) = started_with(&store, 1, Calendar::at("2026-12-26")).await;
    quota.configure(day());
    settle(&quota, total(10));
    writer.shutdown().await.unwrap();
    for (today, count) in [("2026-12-26", 10), ("2026-12-25", 10), ("2026-12-27", 0)] {
        let (quota, _writer) = ck_quota::start(store.clone(), Calendar::at(today)).await.unwrap();
        quota.configure(day());
        assert_eq!(used(&quota), count, "{today}");
    }
}

// An admitted request mints one scope per attempt through its Admission.

#[tokio::test]
async fn admitted_request_mints_attempt_scopes_after_the_limit() {
    let (quota, _writer) = started(&Arc::default(), 1).await;
    let admission = admit(&quota);
    let mut failed = admission.scope();
    failed.observe(total(3));
    assert_eq!(quota.settle(&mut failed).unwrap().used, 3);
    let mut fallback = admission.scope();
    fallback.observe(total(7));
    assert_eq!(quota.settle(&mut fallback).unwrap().used, 10);
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::Exhausted);
}

#[tokio::test]
async fn storage_fault_after_admission_still_mints_and_settles() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started_with(&store, 100, Arc::new(PendingClock)).await;
    let admission = admit(&quota);
    store.fail(true);
    settle(&quota, total(3));
    eventually("the fault", || quota.fault().is_some()).await;
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::StorageUnavailable);
    let mut fallback = admission.scope();
    fallback.observe(total(7));
    assert_eq!(quota.settle(&mut fallback).unwrap().used, 10);
}

#[tokio::test]
async fn each_attempt_scope_settles_once() {
    let (quota, _writer) = started(&Arc::default(), 100).await;
    let admission = admit(&quota);
    let (mut first, mut second) = (admission.scope(), admission.scope());
    first.observe(total(3));
    second.observe(total(7));
    assert_eq!(quota.settle(&mut first).unwrap().used, 3);
    assert_eq!(quota.settle(&mut first), Err(AlreadySettled));
    assert_eq!(quota.settle(&mut second).unwrap().used, 10);
    assert_eq!(quota.settle(&mut second), Err(AlreadySettled));
    assert_eq!(used(&quota), 10);
}

mod quota {
    pub(super) mod periods;
    pub(super) mod saves;
}
