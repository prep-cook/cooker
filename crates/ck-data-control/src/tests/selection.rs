use super::*;

/// A selection candidate named by the `api-keys` entry `mock`.
struct Member {
    id: &'static str,
    names: Vec<String>,
    off: bool,
    windows: ck_quota::upstream::Windows,
}

fn member(id: &'static str) -> Member {
    Member {
        id,
        names: vec!["mock".into()],
        off: false,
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
        self.off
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
    Arc::new(Config::parse(&format!("{CONFIG}{routing}")).unwrap())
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

/// A request selects under the `routing` of the view it took. A publication that excludes its
/// only provider, or lowers `request-retry`, changes later requests only.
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

/// A request picks with its own strategy after a publication changes it.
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

/// A publication that turns session affinity off stops bindings for requests already running;
/// everything else they read stays theirs.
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
        let key = (route.providers.join(","), "fast".into(), id.into(), String::new());
        assert_eq!(
            selector.affinity_get(&key, now + Duration::from_secs(5)).as_deref(),
            Some("a"),
            "{id}"
        );
    }
}

/// A result applies the cooling rules of its request's view, not a later publication's.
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

/// The wait before another round reads the request's `request-retry`, not a later one.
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

/// The next round waits for the candidate it can pick, not for a ready one that
/// `routing.providers.exclude` keeps out of it.
#[tokio::test]
async fn the_retry_wait_ignores_an_excluded_candidate() {
    use std::time::Duration;
    let (control, _writer) = control(&Memory::with(&[])).await;
    control.configure(with_routing(
        "routing:\n  retry: {request-retry: 1, max-retry-interval: 30}\n  providers: {exclude: [other]}\n",
    ));
    let view = control.view();
    let routing = view.config().routing();
    let a = member("a");
    let excluded = Member {
        names: vec!["other".into()],
        ..member("b")
    };
    let candidates: [&dyn select::Candidate; 2] = [&excluded, &a];
    let now = std::time::Instant::now();
    let session = select::SessionKeys::default();
    let picked = pick(&control, routing, &route(0), &session, &candidates).unwrap();
    assert_eq!(picked.id, "a");
    let failure = select::Outcome::Failure(select::Failure {
        status: 429,
        go_status: 429,
        retry_after: Some(Duration::from_secs(20)),
        action: ck_quota::upstream::Action {
            cooldown: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let first = route(0);
    let selection = select::Selection {
        routing,
        route: &first,
        session: &session,
        lcp: None,
        exclude: &[],
    };
    control.selector().record(selection, &picked, &a, &failure, now);
    let wait = control
        .selector()
        .retry_wait(routing, &first, &candidates, 429, &["a".into()], now);
    assert_eq!(wait, Some(Duration::from_secs(20)));
}

/// A bound session keeps its credential, and a subagent without a
/// binding of its own takes its parent's.
#[tokio::test]
async fn a_bound_session_and_its_subagent_keep_the_credential() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing("routing:\n  strategy: round-robin\n"));
    let view = control.view();
    let (a, b) = (member("a"), member("b"));
    let candidates: [&dyn select::Candidate; 2] = [&a, &b];
    let session = |id: &str, parent: Option<&str>| select::SessionKeys {
        session: Some(id.into()),
        parent: parent.map(Into::into),
        subagent: parent.is_some(),
        ..Default::default()
    };
    let take =
        |keys: &select::SessionKeys| pick(&control, view.config().routing(), &route(0), keys, &candidates).unwrap();
    let first = take(&session("s1", None));
    let again = take(&session("s1", None));
    assert_eq!(
        (again.id.as_str(), again.pick),
        (first.id.as_str(), select::Pick::Sticky)
    );
    let child = take(&session("s2", Some("s1")));
    assert_eq!(
        (child.id.as_str(), child.pick),
        (first.id.as_str(), select::Pick::Sticky)
    );
}

/// Clients choose their session IDs, so a caller that names another's session, as its own
/// or as a parent, neither reads nor moves that binding.
#[tokio::test]
async fn callers_with_the_same_session_id_do_not_share_a_binding() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    control.configure(with_routing("routing:\n  strategy: round-robin\n"));
    let view = control.view();
    let (a, b) = (member("a"), member("b"));
    let both: [&dyn select::Candidate; 2] = [&a, &b];
    let only_b: [&dyn select::Candidate; 1] = [&b];
    let keys = |caller: &str, id: &str, parent: Option<&str>| select::SessionKeys {
        caller: caller.into(),
        session: Some(id.into()),
        parent: parent.map(Into::into),
        ..Default::default()
    };
    let take = |keys: &select::SessionKeys, candidates: &[&dyn select::Candidate]| {
        pick(&control, view.config().routing(), &route(0), keys, candidates).unwrap()
    };
    let victim = keys("victim", "conv:1", None);
    assert_eq!(take(&victim, &[&a]).id, "a");
    // The other caller binds the same names to another credential.
    for other in [keys("other", "conv:1", None), keys("other", "pck:1", Some("conv:1"))] {
        assert_ne!(take(&other, &only_b).pick, select::Pick::Rebind, "no binding was read");
    }
    let again = take(&victim, &both);
    assert_eq!((again.id.as_str(), again.pick), ("a", select::Pick::Sticky));
    let other = take(&keys("other", "conv:1", None), &both);
    assert_eq!((other.id.as_str(), other.pick), ("b", select::Pick::Sticky));

    // Their prompt-cache keys differ, so only the conversation both fall back to can meet.
    let victim = keys("victim", "pck:victim", Some("conv:2"));
    assert_eq!(take(&victim, &[&a]).id, "a");
    let other = keys("other", "pck:other", Some("conv:2"));
    assert_eq!(take(&other, &only_b).pick, select::Pick::Fresh, "no binding was read");
    for (caller, id) in [("victim", "a"), ("other", "b")] {
        let next = take(&keys(caller, "pck:next", Some("conv:2")), &both);
        assert_eq!((next.id.as_str(), next.pick), (id, select::Pick::Sticky), "{caller}");
    }
}

/// A disabled candidate is never picked.
#[tokio::test]
async fn a_disabled_candidate_is_not_picked() {
    let memory = Memory::with(&[]);
    let (control, _writer) = control(&memory).await;
    let view = control.view();
    let mut a = member("a");
    a.off = true;
    let candidates: [&dyn select::Candidate; 1] = [&a];
    let session = select::SessionKeys::default();
    assert!(pick(&control, view.config().routing(), &route(0), &session, &candidates).is_err());
}
