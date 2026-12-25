use super::*;
use ck_quota::{Clock, Record, Snapshot, Store};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const CONFIG: &str = "access:\n  api-keys: [legacy-key]\n  control-keys:\n    - {ref: demo, key: demo-key}\n    - {ref: empty, key: empty-key}\n    - {ref: other, key: other-key}\nquota: {directory: /q}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{api-key: sk-up}]\n      models: [{name: up-model, alias: fast}]\n";

/// An in-memory image whose saves can fail or wait at a gate.
#[derive(Default)]
struct Memory {
    image: Mutex<Option<Snapshot>>,
    fail: AtomicBool,
    closed: Mutex<bool>,
    opened: Condvar,
}

impl Memory {
    fn with(records: &[(&str, u64)]) -> Arc<Memory> {
        let memory = Memory::default();
        *memory.image.lock().unwrap() = Some(Snapshot {
            format: ck_quota::FORMAT,
            revision: 1,
            records: records
                .iter()
                .map(|&(name, remaining)| (name.to_owned(), Record { remaining }))
                .collect::<BTreeMap<_, _>>(),
        });
        Arc::new(memory)
    }

    fn close_gate(&self) {
        *self.closed.lock().unwrap() = true;
    }

    fn open_gate(&self) {
        *self.closed.lock().unwrap() = false;
        self.opened.notify_all();
    }
}

impl Store for Memory {
    fn load(&self) -> io::Result<Option<Snapshot>> {
        Ok(self.image.lock().unwrap().clone())
    }

    fn save(&self, snapshot: &Snapshot) -> io::Result<()> {
        let mut closed = self.closed.lock().unwrap();
        while *closed {
            closed = self.opened.wait(closed).unwrap();
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected save failure"));
        }
        *self.image.lock().unwrap() = Some(snapshot.clone());
        Ok(())
    }
}

/// Retries never sleep for real.
struct Instant;

impl Clock for Instant {
    fn sleep(&self, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
}

async fn control(memory: &Arc<Memory>) -> (DataControl, ck_quota::Writer) {
    let config = Arc::new(Config::parse(CONFIG).unwrap());
    let (quota, writer) = ck_quota::start(memory.clone(), Arc::new(Instant)).await.unwrap();
    (DataControl::new(config, quota, RequestIds::new(16)), writer)
}

fn output(n: u32) -> DataRef {
    DataRef {
        kind: DataKind::Document,
        purpose: Purpose::AttemptOutput,
        source: u64::from(n),
        after: 0,
        generation: u64::from(n),
    }
}

/// Attempt #1 of `request`, which it then no longer holds (as the flow's last attempt).
fn bind(control: &DataControl, request: RequestContext) -> Attempt<()> {
    control.attempt(&request, 1, (), output(1))
}

fn usage(total: u64) -> Usage {
    Usage {
        total: Some(total),
        input: None,
        output: None,
    }
}

fn refusal(result: Result<RequestContext, Refused>) -> Refusal {
    match result.unwrap_err() {
        Refused::Quota { reason, .. } => reason,
        other => panic!("{other:?}"),
    }
}

async fn wait_saved(control: &DataControl) {
    for _ in 0..500 {
        let revisions = control.quota().revisions();
        if revisions.saved == revisions.live {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never saved: {:?}", control.quota().revisions());
}

#[tokio::test]
async fn keys_resolve_to_records_not_identities() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    assert!(control.view().requires_key());
    assert_eq!(control.view().resolve(b"demo-key"), Some(KeyRecord::Control("demo")));
    assert_eq!(control.view().resolve(b"legacy-key"), Some(KeyRecord::Legacy));
    assert_eq!(control.view().resolve(b"demo"), None);
    assert_eq!(control.view().resolve(b""), None);
}

#[tokio::test]
async fn without_key_lists_everyone_is_open() {
    let config = Config::parse(
        "api-keys: {openai-compatibility: [{base-url: http://u, keys: [{api-key: k}], models: [{name: m}]}]}\n",
    )
    .unwrap();
    let (quota, _writer) = ck_quota::start(Memory::with(&[]), Arc::new(Instant)).await.unwrap();
    let control = DataControl::new(Arc::new(config), quota, RequestIds::new(4));
    assert!(!control.view().requires_key());
    assert_eq!(control.view().resolve(b"anything"), Some(KeyRecord::Open));
    assert!(control.admit(KeyRecord::Open).unwrap().record().is_none());
}

/// A zero balance is refused at admission.
#[tokio::test]
async fn admission_checks_the_balance() {
    let memory = Memory::with(&[("demo", 10), ("empty", 0)]);
    let (control, _writer) = control(&memory).await;
    assert_eq!(refusal(control.admit(KeyRecord::Control("empty"))), Refusal::Exhausted);
    let admitted = control.admit(KeyRecord::Control("demo")).unwrap();
    assert_eq!(admitted.record(), Some("demo"));
}

/// A configured record that was never initialized is refused, not unlimited.
#[tokio::test]
async fn an_uninitialized_record_is_refused() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    assert_eq!(
        refusal(control.admit(KeyRecord::Control("other"))),
        Refusal::NotInitialized
    );
}

/// A storage fault pauses admission of quota records, not of legacy keys, and
/// a successful retry resumes it.
#[tokio::test]
async fn a_storage_fault_pauses_quota_admission() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    memory.fail.store(true, Ordering::SeqCst);
    let attempt = bind(&control, control.admit(KeyRecord::Control("demo")).unwrap());
    let outcome = control.complete(attempt.completion, Some(usage(3)));
    assert_eq!(outcome.charge, Charge::Reported(3));
    for _ in 0..500 {
        if control.quota().fault().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        refusal(control.admit(KeyRecord::Control("demo"))),
        Refusal::StorageUnavailable
    );
    assert!(control.admit(KeyRecord::Legacy).is_ok());
}

#[tokio::test]
async fn a_refusal_keeps_the_request_id_until_it_is_dropped() {
    let memory = Memory::with(&[("empty", 0)]);
    let (control, _writer) = control(&memory).await;
    let refused = control.admit(KeyRecord::Control("empty")).unwrap_err();
    assert_eq!(control.request_ids().live(), 1);
    drop(refused);
    assert_eq!(control.request_ids().live(), 0);
}

#[tokio::test]
async fn a_full_request_id_set_refuses_admission() {
    let config = Arc::new(Config::parse(CONFIG).unwrap());
    let (quota, _writer) = ck_quota::start(Memory::with(&[]), Arc::new(Instant)).await.unwrap();
    let control = DataControl::new(config, quota, RequestIds::new(1));
    let first = control.admit(KeyRecord::Legacy).unwrap();
    assert!(matches!(
        control.admit(KeyRecord::Legacy),
        Err(Refused::Busy(IdsExhausted))
    ));
    drop(first);
    assert!(control.admit(KeyRecord::Legacy).is_ok());
}

/// Three attempts of one request are numbered 1, 2, 3, share its
/// request ID, each settle their own scope once, and the ID returns only after the last
/// holder is gone.
#[tokio::test]
async fn attempts_share_the_request_and_each_settles_its_own_scope() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    let request = control.admit(KeyRecord::Control("demo")).unwrap();
    let id = request.id();
    let attempts: Vec<Attempt<()>> = (1..=3).map(|n| control.attempt(&request, n, (), output(n))).collect();
    drop(request);
    for (n, attempt) in attempts.iter().enumerate() {
        assert_eq!((attempt.number, attempt.request.id()), (n as u32 + 1, id));
    }
    let mut remaining = Vec::new();
    for attempt in attempts {
        assert_eq!(control.request_ids().live(), 1, "held until the last attempt is done");
        let outcome = control.complete(attempt.completion, Some(usage(3)));
        remaining.push(outcome.settlement.unwrap().unwrap().remaining);
    }
    assert_eq!(remaining, [7, 4, 1], "each attempt charged once");
    assert_eq!(control.request_ids().live(), 0);
}

#[tokio::test]
async fn completion_settles_the_reported_usage_once_and_releases_the_id() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, writer) = control(&memory).await;
    let request = control.admit(KeyRecord::Control("demo")).unwrap();
    let id = request.id();
    let attempt = bind(&control, request);
    assert_eq!((attempt.number, attempt.request.id()), (1, id));
    drop(attempt.request);
    assert_eq!(control.request_ids().live(), 1, "the completion still holds the ID");
    let outcome = control.complete(attempt.completion, Some(usage(7)));
    assert_eq!(outcome.record.as_deref(), Some("demo"));
    assert_eq!(outcome.charge, Charge::Reported(7));
    let settlement = outcome.settlement.unwrap().unwrap();
    assert_eq!((settlement.remaining, settlement.live_revision), (3, 2));
    assert_eq!(control.quota().balance("demo"), Some(3));
    assert_eq!(outcome.request.id(), id);
    drop(outcome);
    assert_eq!(control.request_ids().live(), 0);
    writer.shutdown().await.unwrap();
    assert_eq!(
        memory.image.lock().unwrap().as_ref().unwrap().records["demo"].remaining,
        3
    );
}

/// No usage charges nothing and is marked unreported.
#[tokio::test]
async fn missing_usage_charges_zero_and_is_unreported() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    let attempt = bind(&control, control.admit(KeyRecord::Control("demo")).unwrap());
    let outcome = control.complete(attempt.completion, None);
    assert_eq!(outcome.charge, Charge::Unreported);
    assert_eq!(outcome.settlement.unwrap().unwrap().charge, Charge::Unreported);
    assert_eq!(control.quota().balance("demo"), Some(10));
    assert_eq!(
        control.quota().revisions().live,
        1,
        "nothing changed, so no new revision"
    );
}

#[tokio::test]
async fn legacy_keys_are_never_charged() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    let attempt = bind(&control, control.admit(KeyRecord::Legacy).unwrap());
    let outcome = control.complete(attempt.completion, Some(usage(4)));
    assert_eq!((outcome.record, outcome.charge), (None, Charge::Reported(4)));
    assert!(outcome.settlement.is_none());
    assert_eq!(control.quota().balance("demo"), Some(10));
    assert_eq!(control.quota().revisions().live, 1);
}

/// Completing does not wait for the save; the next admission sees the new
/// in-memory balance while the saved revision lags, and catches up once the save runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_does_not_wait_for_a_blocked_save() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, writer) = control(&memory).await;
    memory.close_gate();
    let attempt = bind(&control, control.admit(KeyRecord::Control("demo")).unwrap());
    let completion = attempt.completion;
    let completed = std::thread::scope(|scope| {
        let (sent, received) = std::sync::mpsc::channel();
        let control = &control;
        scope.spawn(move || sent.send(control.complete(completion, Some(usage(4)))).unwrap());
        let completed = received.recv_timeout(Duration::from_secs(5));
        // Open the gate before failing, so a waiting completion can end and the scope join.
        if completed.is_err() {
            memory.open_gate();
        }
        completed.expect("completion waited for the save")
    });
    assert_eq!(completed.revisions, Revisions { live: 2, saved: 1 });
    let second = bind(&control, control.admit(KeyRecord::Control("demo")).unwrap());
    let outcome = control.complete(second.completion, Some(usage(5)));
    assert_eq!(outcome.settlement.unwrap().unwrap().remaining, 1);
    assert!(control.quota().revisions().saved < control.quota().revisions().live);
    memory.open_gate();
    wait_saved(&control).await;
    writer.shutdown().await.unwrap();
    assert_eq!(
        memory.image.lock().unwrap().as_ref().unwrap().records["demo"].remaining,
        1
    );
}

/// Go `nextModelPoolOffset` (conductor_models.go): per-key cursor, no advance for
/// single-entry pools or blank keys, reset to zero at the int32 guard.
#[tokio::test]
async fn pool_offsets_rotate_per_key_like_go() {
    let (control, _writer) = control(&Arc::new(Memory::default())).await;
    let offsets: Vec<usize> = (0..4).map(|_| control.next_pool_offset("a|openai|m", 3)).collect();
    assert_eq!(offsets, [0, 1, 2, 0]);
    assert_eq!(control.next_pool_offset(" a|openai|m ", 3), 1, "keys are trimmed");
    assert_eq!(
        control.next_pool_offset("b|openai|m", 3),
        0,
        "keys rotate independently"
    );
    assert_eq!(control.next_pool_offset("c", 1), 0);
    assert_eq!(
        control.next_pool_offset("c", 2),
        0,
        "a single-entry pool does not advance"
    );
    assert_eq!(control.next_pool_offset("  ", 2), 0);
    control.pools.lock().unwrap().insert("d".into(), 2_147_483_641);
    assert_eq!(control.next_pool_offset("d", 3), 0, "the guard resets before use");
    assert_eq!(control.next_pool_offset("d", 3), 1);
}

/// `CONFIG` without the `demo` control key and with a new `fresh` one.
const SWAPPED: &str = "access:\n  api-keys: [legacy-key]\n  control-keys:\n    - {ref: empty, key: empty-key}\n    - {ref: other, key: other-key}\n    - {ref: fresh, key: fresh-key}\nquota: {directory: /q}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{api-key: sk-up}]\n      models: [{name: up-model, alias: fast}]\n";

/// A request admitted before a configuration swap keeps the view it
/// took and its admission to the end; the swap changes later requests only.
#[tokio::test]
async fn a_request_admitted_before_a_swap_keeps_its_view_and_admission() {
    let memory = Memory::with(&[("demo", 100), ("other", 5)]);
    let (control, _writer) = control(&memory).await;
    let view = control.view();
    let record = view.resolve(b"demo-key").unwrap();
    assert_eq!(record, KeyRecord::Control("demo"));
    let request = control.admit(record).unwrap();
    control.configure(Arc::new(Config::parse(SWAPPED).unwrap()));
    // The request's own view still knows its key; the installed one does not.
    assert_eq!(view.resolve(b"demo-key"), Some(KeyRecord::Control("demo")));
    assert_eq!(control.view().resolve(b"demo-key"), None);
    assert_eq!(request.record(), Some("demo"));
    // A fallback attempt after the swap still mints its scope from the admission.
    let attempt = control.attempt(&request, 2, (), output(2));
    let outcome = control.complete(attempt.completion, Some(usage(7)));
    assert_eq!(outcome.record.as_deref(), Some("demo"));
    assert_eq!(control.quota().balance("demo"), Some(93));
}

/// A control key a swap removes still gets the usage of its in-flight
/// attempts settled to its own record.
#[tokio::test]
async fn a_control_key_removed_by_a_swap_settles_its_in_flight_usage() {
    let memory = Memory::with(&[("demo", 100)]);
    let (control, _writer) = control(&memory).await;
    let attempt = bind(&control, control.admit(KeyRecord::Control("demo")).unwrap());
    control.configure(Arc::new(Config::parse(SWAPPED).unwrap()));
    let outcome = control.complete(attempt.completion, Some(usage(30)));
    assert_eq!(outcome.record.as_deref(), Some("demo"));
    assert!(matches!(outcome.settlement, Some(Ok(_))), "{:?}", outcome.settlement);
    assert_eq!(control.quota().balance("demo"), Some(70));
}

/// A ref a swap newly lists without a quota record is refused at admission
/// (403 quota_not_initialized); no balance is created for it.
#[tokio::test]
async fn a_newly_listed_ref_without_a_record_is_refused() {
    let memory = Memory::with(&[("demo", 100)]);
    let (control, _writer) = control(&memory).await;
    control.configure(Arc::new(Config::parse(SWAPPED).unwrap()));
    let view = control.view();
    let record = view.resolve(b"fresh-key").unwrap();
    assert_eq!(record, KeyRecord::Control("fresh"));
    assert_eq!(refusal(control.admit(record)), Refusal::NotInitialized);
    assert_eq!(control.quota().balance("fresh"), None);
}

mod selection;
