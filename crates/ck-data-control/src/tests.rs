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

/// §5.5 item 1: a zero balance is refused at admission.
#[tokio::test]
async fn admission_checks_the_balance() {
    let memory = Memory::with(&[("demo", 10), ("empty", 0)]);
    let (control, _writer) = control(&memory).await;
    assert_eq!(refusal(control.admit(KeyRecord::Control("empty"))), Refusal::Exhausted);
    let admitted = control.admit(KeyRecord::Control("demo")).unwrap();
    assert_eq!(admitted.record(), Some("demo"));
}

/// §5.5 item 3: a configured record that was never initialized is refused, not unlimited.
#[tokio::test]
async fn an_uninitialized_record_is_refused() {
    let memory = Memory::with(&[("demo", 10)]);
    let (control, _writer) = control(&memory).await;
    assert_eq!(
        refusal(control.admit(KeyRecord::Control("other"))),
        Refusal::NotInitialized
    );
}

/// §5.5 item 2: a storage fault pauses admission of quota records, not of legacy keys, and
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

/// slice-2-plan §6.3: three attempts of one request are numbered 1, 2, 3, share its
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

/// §5.5 item 6: no usage charges nothing and is marked unreported.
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

/// §5.5 item 8: completing does not wait for the save; the next admission sees the new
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

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs
// `pool_offsets_rotate_per_key_like_go` (:5553-5574). Changed: the rotation lives on data
// control, built by this file's `control`, instead of a test `Runtime` with executors.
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

/// L2f D2 (design §11): a request admitted before a configuration swap keeps the view it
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

/// L2f D2 (design §16): a control key a swap removes still gets the usage of its in-flight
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

/// L2f D2: a ref a swap newly lists without a quota record is refused at admission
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

/// A selection candidate named by the `api-keys` entry `mock`.
struct Member {
    id: &'static str,
    names: Vec<String>,
    windows: ck_quota::upstream::Windows,
}

fn member(id: &'static str) -> Member {
    Member {
        id,
        names: vec!["mock".into()],
        windows: Default::default(),
    }
}

impl ck_quota::upstream::Member for Member {
    fn id(&self) -> &str {
        self.id
    }
    fn provider(&self) -> &str {
        "openai-compatibility"
    }
    fn weight(&self) -> i64 {
        1
    }
    fn model(&self) -> &str {
        "up-model"
    }
    fn windows(&self) -> &ck_quota::upstream::Windows {
        &self.windows
    }
    fn tokens(&self) -> &str {
        ""
    }
}

impl select::Candidate for Member {
    fn selector_names(&self) -> &[String] {
        &self.names
    }
    fn prefix(&self) -> &str {
        ""
    }
    fn priority(&self) -> i64 {
        0
    }
    fn disabled(&self) -> bool {
        false
    }
    fn retry_limit(&self) -> Option<usize> {
        None
    }
    fn cooling_disabled(&self) -> bool {
        false
    }
    fn revision(&self) -> u64 {
        1
    }
}

fn route(retry_round: usize) -> select::RouteMatch {
    select::RouteMatch {
        model: "fast".into(),
        providers: vec!["openai-compatibility".into()],
        load_balancer: None,
        retry_round,
    }
}

fn with_routing(routing: &str) -> Arc<Config> {
    Arc::new(
        Config::parse(&CONFIG.replace(
            "quota: {directory: /q}\n",
            &format!("quota: {{directory: /q}}\n{routing}"),
        ))
        .unwrap(),
    )
}

fn pick(
    control: &DataControl,
    routing: &ck_config::routing::Routing,
    route: &select::RouteMatch,
    session: &select::SessionKeys,
    candidates: &[&dyn select::Candidate],
) -> Result<select::Picked, select::AcquireError> {
    let selection = select::Selection {
        routing,
        route,
        session,
        lcp: None,
        exclude: &[],
    };
    control
        .selector()
        .pick(selection, candidates, std::time::Instant::now())
}

/// L2f fix (design §11, old `Lease::policy`): a request selects under the `routing` of the
/// view it took. A publication that excludes its only provider, or lowers
/// `request-retry`, changes later requests only.
#[tokio::test]
async fn a_request_selects_under_its_own_routing() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing("routing:\n  retry:\n    request-retry: 1\n"));
    let before = control.view();
    control.configure(with_routing("routing:\n  providers:\n    exclude: [mock]\n"));
    let after = control.view();
    let a = member("a");
    let candidates: [&dyn select::Candidate; 1] = [&a];
    let session = select::SessionKeys::default();
    for round in [0, 1] {
        let picked = pick(
            &control,
            before.config().routing(),
            &route(round),
            &session,
            &candidates,
        );
        assert_eq!(picked.map(|p| p.id).as_deref(), Ok("a"), "round {round}");
    }
    assert!(
        pick(&control, after.config().routing(), &route(0), &session, &candidates).is_err(),
        "the new view excludes mock"
    );
    control.configure(with_routing(""));
    assert!(
        pick(
            &control,
            control.view().config().routing(),
            &route(1),
            &session,
            &candidates
        )
        .is_err(),
        "the new view allows no retry round"
    );
}

/// L2f fix: a request picks with its own strategy after a publication changes it.
#[tokio::test]
async fn a_request_keeps_its_strategy() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing(
        "routing:\n  strategy: fill-first\n  session-affinity: false\n",
    ));
    let before = control.view();
    control.configure(with_routing(
        "routing:\n  strategy: round-robin\n  session-affinity: false\n",
    ));
    let after = control.view();
    let (a, b) = (member("a"), member("b"));
    let candidates: [&dyn select::Candidate; 2] = [&a, &b];
    let session = select::SessionKeys::default();
    let ids = |routing: &ck_config::routing::Routing| -> Vec<String> {
        (0..4)
            .map(|_| pick(&control, routing, &route(0), &session, &candidates).unwrap().id)
            .collect()
    };
    let old = ids(before.config().routing());
    assert!(old.iter().all(|id| *id == old[0]), "fill-first stays: {old:?}");
    let new = ids(after.config().routing());
    assert!(new.iter().any(|id| *id != new[0]), "round-robin rotates: {new:?}");
}

/// L2f fix (old `affinity_off`, scheduler.rs:833-856): a publication that turns session
/// affinity off stops bindings for requests already running; everything else they read
/// stays theirs.
#[tokio::test]
async fn turning_affinity_off_stops_bindings_of_running_requests() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing("routing:\n  session-affinity: true\n"));
    let before = control.view();
    let a = member("a");
    let candidates: [&dyn select::Candidate; 1] = [&a];
    let session = select::SessionKeys {
        session: Some("s1".into()),
        ..Default::default()
    };
    pick(&control, before.config().routing(), &route(0), &session, &candidates).unwrap();
    assert!(!control.selector().affinity_is_empty(), "bound under affinity");
    control.configure(with_routing("routing:\n  session-affinity: false\n"));
    assert!(
        control.selector().affinity_is_empty(),
        "the change cleared the bindings"
    );
    let picked = pick(&control, before.config().routing(), &route(0), &session, &candidates).unwrap();
    assert_eq!(picked.pick, select::Pick::Fresh);
    assert!(control.selector().affinity_is_empty(), "no new binding");
}

/// Selecting and extending a sticky binding both read the request's TTL, even after a
/// publication cleared shared bindings and installed a different TTL.
#[tokio::test]
async fn affinity_pick_and_result_use_the_requests_ttl() {
    use std::time::{Duration, Instant};
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing("routing:\n  session-affinity-ttl: 30s\n"));
    let before = control.view();
    control.configure(with_routing("routing:\n  session-affinity-ttl: 2s\n"));
    let a = member("a");
    let candidates: [&dyn select::Candidate; 1] = [&a];
    let route = route(0);
    let now = Instant::now();
    let selector = control.selector();
    for (id, finalize) in [("pick", false), ("result", true)] {
        let session = select::SessionKeys {
            session: Some(id.into()),
            ..Default::default()
        };
        let selection = select::Selection {
            routing: before.config().routing(),
            route: &route,
            session: &session,
            lcp: None,
            exclude: &[],
        };
        let picked = selector.pick(selection, &candidates, now).unwrap();
        if finalize {
            selector.record(
                selection,
                &picked,
                &a,
                &select::Outcome::Success,
                now + Duration::from_secs(1),
            );
        }
        let key = (route.providers.join(","), route.model.clone(), id.into());
        assert_eq!(
            selector.affinity_get(&key, now + Duration::from_secs(5)).as_deref(),
            Some("a"),
            "{id}"
        );
    }
}

/// L2f fix (old `Lease::policy` passed to `record_dispatched`): a result applies the
/// cooling rules of its request's view, not a later publication's.
#[tokio::test]
async fn a_result_cools_under_its_own_routing() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    let before = control.view();
    control.configure(with_routing(
        "routing:\n  cooldown:\n    transient-error-cooldown-seconds: -1\n",
    ));
    let after = control.view();
    let failure = select::Outcome::Failure(select::Failure {
        status: 503,
        go_status: 503,
        text: "service unavailable".into(),
        action: ck_quota::upstream::Action {
            cooldown: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let session = select::SessionKeys::default();
    let now = std::time::Instant::now();
    for (id, view, cools) in [("a", &before, true), ("b", &after, false)] {
        let m = member(id);
        let candidates: [&dyn select::Candidate; 1] = [&m];
        let routing = view.config().routing();
        let picked = pick(&control, routing, &route(0), &session, &candidates).unwrap();
        let route = route(0);
        let selection = select::Selection {
            routing,
            route: &route,
            session: &session,
            lcp: None,
            exclude: &[],
        };
        control.selector().record(selection, &picked, &m, &failure, now);
        assert_eq!(
            control.selector().upstream().cooling(id, "up-model", now),
            cools,
            "{id}"
        );
    }
}

/// L2f fix (old `retry_wait(&selection, &policy, ..)`, runtime/state.rs:2600-2645): the
/// wait before another round reads the request's `request-retry`, not a later one.
#[tokio::test]
async fn the_retry_wait_reads_the_requests_routing() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing("routing:\n  retry:\n    request-retry: 1\n"));
    let before = control.view();
    control.configure(with_routing(""));
    let after = control.view();
    let a = member("a");
    let candidates: [&dyn select::Candidate; 1] = [&a];
    let wait = |view: &View| {
        control.selector().retry_wait(
            view.config().routing(),
            &route(0),
            &candidates,
            500,
            &[],
            std::time::Instant::now(),
        )
    };
    assert_eq!(wait(&before), Some(std::time::Duration::ZERO));
    assert_eq!(wait(&after), None);
}
