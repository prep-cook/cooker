use super::*;
use ck_quota::{Clock, Image, Record, Store};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// `key-1` has no limit, `key-2` one of 10 tokens and `key-3` one of 5.
const CONFIG: &str = "access:\n  api-keys:\n    - plain-key\n    - {key: demo-key, limit: {tokens: 10, reset: never}}\n    - {key: full-key, limit: {tokens: 5, reset: never}}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{api-key: sk-up}]\n      models: [{name: up-model, alias: fast}]\n";

/// An in-memory image whose saves can fail or wait at a gate.
#[derive(Default)]
struct Memory {
    image: Mutex<Image>,
    fail: AtomicBool,
    closed: Mutex<bool>,
    opened: Condvar,
}

impl Memory {
    fn with(records: &[(&str, u64)]) -> Arc<Memory> {
        let memory = Memory::default();
        let record = |used| Record {
            used,
            reset: Reset::Never,
            since: None,
        };
        *memory.image.lock().unwrap() = (records.iter())
            .map(|&(id, used)| (id.to_owned(), record(used)))
            .collect();
        Arc::new(memory)
    }

    fn saved_use(&self, id: &str) -> Option<u64> {
        self.image.lock().unwrap().get(id).map(|record| record.used)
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
    fn load(&self) -> io::Result<Image> {
        Ok(self.image.lock().unwrap().clone())
    }

    fn save(&self, image: &Image) -> io::Result<()> {
        let mut closed = self.closed.lock().unwrap();
        while *closed {
            closed = self.opened.wait(closed).unwrap();
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected save failure"));
        }
        *self.image.lock().unwrap() = image.clone();
        Ok(())
    }
}

/// Retries never sleep for real.
struct Instant;

impl Clock for Instant {
    fn today(&self) -> chrono::NaiveDate {
        chrono::Local::now().date_naive()
    }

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

fn used(control: &DataControl, id: &str) -> Option<u64> {
    control.quota().standing(id).map(|standing| standing.used)
}

#[tokio::test]
async fn keys_resolve_to_records_not_identities() {
    let (control, _writer) = control(&Arc::default()).await;
    let view = control.view();
    assert!(view.requires_key());
    assert_eq!(view.resolve(b"demo-key"), Ok(KeyRecord::Key("key-2")));
    assert_eq!(view.resolve(b"plain-key"), Ok(KeyRecord::Key("key-1")));
    assert_eq!(view.resolve(b"key-2"), Err(Denied::Unknown));
    assert_eq!(view.resolve(b""), Err(Denied::Unknown));
}

async fn with_config(text: &str) -> DataControl {
    let config = Arc::new(Config::parse(text).unwrap());
    let (quota, _writer) = ck_quota::start(Memory::with(&[]), Arc::new(Instant)).await.unwrap();
    DataControl::new(config, quota, RequestIds::new(4))
}

#[tokio::test]
async fn without_client_keys_everyone_is_open() {
    let control = with_config("").await;
    assert!(!control.view().requires_key());
    assert_eq!(control.view().resolve(b"anything"), Ok(KeyRecord::Open));
    assert!(control.admit(KeyRecord::Open).unwrap().record().is_none());
}

/// Neither every key off nor every key past its time opens the server.
#[tokio::test]
async fn keys_that_are_all_disabled_or_expired_do_not_open_access() {
    let off = "{key: off, disabled: true, expires-at: 2001-01-01T00:00:00Z}";
    let past = "{key: past, expires-at: 2001-01-01T00:00:00Z}";
    let control = with_config(&format!("access: {{api-keys: [{off}, {past}]}}\n")).await;
    let view = control.view();
    assert!(view.requires_key());
    assert_eq!(view.resolve(b"off"), Err(Denied::Disabled), "off before past its time");
    assert_eq!(view.resolve(b"past"), Err(Denied::Expired));
    assert_eq!(view.resolve(b"other"), Err(Denied::Unknown));
    assert_eq!(view.resolve(b""), Err(Denied::Unknown));
}

#[tokio::test]
async fn a_key_expires_at_its_instant() {
    let control = with_config("access: {api-keys: [{key: k, expires-at: 2027-01-31T08:00:00+08:00}]}\n").await;
    let view = control.view();
    let at = |now: &str| view.resolve_at(b"k", now.parse().unwrap());
    assert_eq!(at("2027-01-30T23:59:59.999Z"), Ok(KeyRecord::Key("key-1")));
    assert_eq!(at("2027-01-31T00:00:00Z"), Err(Denied::Expired));
    assert_eq!(at("2027-01-31T00:00:01Z"), Err(Denied::Expired));
}

#[tokio::test]
async fn admission_checks_the_limit() {
    let memory = Memory::with(&[("key-2", 9), ("key-3", 5)]);
    let (control, _writer) = control(&memory).await;
    assert_eq!(refusal(control.admit(KeyRecord::Key("key-3"))), Refusal::Exhausted);
    let admitted = control.admit(KeyRecord::Key("key-2")).unwrap();
    assert_eq!((admitted.record(), admitted.limited()), (Some("key-2"), true));
    let admitted = control.admit(KeyRecord::Key("key-1")).unwrap();
    assert_eq!((admitted.record(), admitted.limited()), (Some("key-1"), false));
}

/// A storage fault pauses admission of keys with a limit, not of others, and
/// a successful retry resumes it.
#[tokio::test]
async fn a_storage_fault_pauses_quota_admission() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    memory.fail.store(true, Ordering::SeqCst);
    let attempt = bind(&control, control.admit(KeyRecord::Key("key-2")).unwrap());
    let outcome = control.complete(attempt.completion, Some(usage(3)));
    assert_eq!(outcome.charge, Charge::Reported(3));
    for _ in 0..500 {
        if control.quota().fault().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        refusal(control.admit(KeyRecord::Key("key-2"))),
        Refusal::StorageUnavailable
    );
    assert!(control.admit(KeyRecord::Key("key-1")).is_ok());
}

#[tokio::test]
async fn a_refusal_keeps_the_request_id_until_it_is_dropped() {
    let memory = Memory::with(&[("key-3", 5)]);
    let (control, _writer) = control(&memory).await;
    let refused = control.admit(KeyRecord::Key("key-3")).unwrap_err();
    assert_eq!(control.request_ids().live(), 1);
    drop(refused);
    assert_eq!(control.request_ids().live(), 0);
}

#[tokio::test]
async fn a_full_request_id_set_refuses_admission() {
    let config = Arc::new(Config::parse(CONFIG).unwrap());
    let (quota, _writer) = ck_quota::start(Memory::with(&[]), Arc::new(Instant)).await.unwrap();
    let control = DataControl::new(config, quota, RequestIds::new(1));
    let first = control.admit(KeyRecord::Key("key-1")).unwrap();
    assert!(matches!(
        control.admit(KeyRecord::Key("key-1")),
        Err(Refused::Busy(IdsExhausted))
    ));
    drop(first);
    assert!(control.admit(KeyRecord::Key("key-1")).is_ok());
}

/// Three attempts of one request are numbered 1, 2, 3, share its
/// request ID, each settle their own scope once, and the ID returns only after the last
/// holder is gone.
#[tokio::test]
async fn attempts_share_the_request_and_each_settles_its_own_scope() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    let request = control.admit(KeyRecord::Key("key-2")).unwrap();
    let id = request.id();
    let attempts: Vec<Attempt<()>> = (1..=3).map(|n| control.attempt(&request, n, (), output(n))).collect();
    drop(request);
    for (n, attempt) in attempts.iter().enumerate() {
        assert_eq!((attempt.number, attempt.request.id()), (n as u32 + 1, id));
    }
    let mut counts = Vec::new();
    for attempt in attempts {
        assert_eq!(control.request_ids().live(), 1, "held until the last attempt is done");
        let outcome = control.complete(attempt.completion, Some(usage(3)));
        counts.push(outcome.settlement.unwrap().unwrap().used);
    }
    assert_eq!(counts, [3, 6, 9], "each attempt charged once");
    assert_eq!(control.request_ids().live(), 0);
}

#[tokio::test]
async fn completion_settles_the_reported_usage_once_and_releases_the_id() {
    let memory = Memory::with(&[]);
    let (control, writer) = control(&memory).await;
    let request = control.admit(KeyRecord::Key("key-2")).unwrap();
    let id = request.id();
    let attempt = bind(&control, request);
    assert_eq!((attempt.number, attempt.request.id()), (1, id));
    drop(attempt.request);
    assert_eq!(control.request_ids().live(), 1, "the completion still holds the ID");
    let outcome = control.complete(attempt.completion, Some(usage(7)));
    assert_eq!(outcome.charge, Charge::Reported(7));
    assert_eq!(outcome.settlement.unwrap().unwrap().used, 7);
    assert_eq!(used(&control, "key-2"), Some(7));
    assert_eq!(outcome.request.id(), id);
    drop(outcome);
    assert_eq!(control.request_ids().live(), 0);
    writer.shutdown().await.unwrap();
    assert_eq!(memory.saved_use("key-2"), Some(7));
}

/// No usage charges nothing and is marked unreported.
#[tokio::test]
async fn missing_usage_charges_zero_and_is_unreported() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    let attempt = bind(&control, control.admit(KeyRecord::Key("key-2")).unwrap());
    let outcome = control.complete(attempt.completion, None);
    assert_eq!(outcome.charge, Charge::Unreported);
    assert_eq!(outcome.settlement.unwrap().unwrap().charge, Charge::Unreported);
    assert_eq!(used(&control, "key-2"), Some(0));
    assert_eq!(
        control.quota().revisions().live,
        0,
        "nothing changed, so no new revision"
    );
}

#[tokio::test]
async fn keys_without_a_limit_are_never_counted() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    let attempt = bind(&control, control.admit(KeyRecord::Key("key-1")).unwrap());
    let outcome = control.complete(attempt.completion, Some(usage(4)));
    assert_eq!(outcome.charge, Charge::Reported(4));
    assert!(outcome.settlement.is_none());
    assert_eq!(used(&control, "key-1"), None);
    assert_eq!(control.quota().revisions().live, 0);
}

/// Completing does not wait for the save; the next admission sees the new
/// in-memory count while the saved revision lags, and a stop saves what is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_does_not_wait_for_a_blocked_save() {
    let memory = Memory::with(&[]);
    let (control, writer) = control(&memory).await;
    memory.close_gate();
    let attempt = bind(&control, control.admit(KeyRecord::Key("key-2")).unwrap());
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
    assert_eq!(completed.revisions, Revisions { live: 1, saved: 0 });
    let second = bind(&control, control.admit(KeyRecord::Key("key-2")).unwrap());
    let outcome = control.complete(second.completion, Some(usage(5)));
    assert_eq!(outcome.settlement.unwrap().unwrap().used, 9);
    assert!(control.quota().revisions().saved < control.quota().revisions().live);
    memory.open_gate();
    writer.shutdown().await.unwrap();
    assert_eq!(memory.saved_use("key-2"), Some(9));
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

/// `CONFIG` with only its key without a limit.
const SWAPPED: &str = "access:\n  api-keys: [plain-key]\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{api-key: sk-up}]\n      models: [{name: up-model, alias: fast}]\n";

/// A request admitted before a configuration swap keeps the view it
/// took and its admission to the end; the swap changes later requests only.
#[tokio::test]
async fn a_request_admitted_before_a_swap_keeps_its_view_and_admission() {
    let (control, _writer) = control(&Arc::default()).await;
    let view = control.view();
    let record = view.resolve(b"demo-key").unwrap();
    let request = control.admit(record).unwrap();
    control.configure(Arc::new(Config::parse(SWAPPED).unwrap()));
    // The request's own view still knows its key; the installed one does not.
    assert_eq!(view.resolve(b"demo-key"), Ok(record));
    assert_eq!(control.view().resolve(b"demo-key"), Err(Denied::Unknown));
    assert_eq!(request.record(), Some("key-2"));
    // A fallback attempt after the swap still mints its scope from the admission; the count of
    // the removed key is gone and stays gone.
    let attempt = control.attempt(&request, 2, (), output(2));
    let outcome = control.complete(attempt.completion, Some(usage(7)));
    assert_eq!(outcome.settlement.unwrap().unwrap().charge, Charge::Reported(0));
    assert_eq!(used(&control, "key-2"), None);
}

/// Enabled again, expiry moved or limit raised: the next request passes, its count kept.
#[tokio::test]
async fn a_changed_setting_holds_from_the_next_request_on() {
    let control = with_config("access: {api-keys: [{key: k, limit: {tokens: 5, reset: never}}]}\n").await;
    let attempt = bind(&control, control.admit(KeyRecord::Key("key-1")).unwrap());
    drop(control.complete(attempt.completion, Some(usage(5))));
    let set = |settings: &str| {
        let text = format!("access: {{api-keys: [{{key: k, {settings}}}]}}\n");
        control.configure(Arc::new(Config::parse(&text).unwrap()));
        let view = control.view();
        view.resolve(b"k").map(|record| control.admit(record).is_ok())
    };
    assert_eq!(set("limit: {tokens: 5, reset: never}"), Ok(false));
    assert_eq!(set("limit: {tokens: 6, reset: never}"), Ok(true));
    assert_eq!(set("limit: {tokens: 5, reset: never}"), Ok(false));
    assert_eq!(
        set("disabled: true, limit: {tokens: 6, reset: never}"),
        Err(Denied::Disabled)
    );
    let past = "expires-at: 2001-01-01T00:00:00Z, limit: {tokens: 6, reset: never}";
    assert_eq!(set(past), Err(Denied::Expired));
    assert_eq!(set("limit: {tokens: 6, reset: never}"), Ok(true));
    assert_eq!(used(&control, "key-1"), Some(5));
}

mod selection;
