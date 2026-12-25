//! A session stays bound to its account.

use super::*;

#[test]
fn session_stays_on_its_account() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let routing = "routing:\n  strategy: round-robin\n  session-affinity: true\n";
    let service = serve(&two(routing, &a, &b), 1000);
    let first = served_by(&service, &[&a, &b], "fast", Some("s1"), 0);
    for n in 1..10 {
        assert_eq!(served_by(&service, &[&a, &b], "fast", Some("s1"), n), first, "s1 stays");
    }
    let mut used = BTreeSet::new();
    for n in 10..30 {
        let session = format!("s{n}");
        used.insert(served_by(&service, &[&a, &b], "fast", Some(&session), n));
    }
    assert_eq!(used.len(), 2, "different sessions spread over both targets");
    let ids: BTreeSet<String> = attempts(&service, 30).iter().map(|l| request_id(l)).collect();
    assert_eq!(ids.len(), 30, "every request has its own request ID");
}

#[test]
fn recovered_priority_does_not_take_back_a_bound_session() {
    let (a, b) = (
        Mock::start(vec![Reply::Json(429, SLOW_DOWN.into())]),
        Mock::start(vec![]),
    );
    let routing = "routing:\n  session-affinity: true\n  providers:\n    order: [up-a, up-b]\n";
    let service = serve(&two(routing, &a, &b), 1000);
    // A cools during s1's first request, which binds s1 to B.
    assert_done(&ask(&service, "fast", Some("s1"), 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1));
    thread::sleep(COOL);
    assert_eq!(served_by(&service, &[&a, &b], "fast", Some("s1"), 1), 1, "s1 keeps B");
    assert_eq!(
        served_by(&service, &[&a, &b], "fast", Some("s2"), 2),
        0,
        "s2 starts on A"
    );
}

#[test]
fn failed_bound_account_rebinds_the_session() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let routing = "routing:\n  session-affinity: true\n  providers:\n    order: [up-a, up-b]\n  cooldown:\n    transient-error-cooldown-seconds: 1\n";
    let service = serve(&two(routing, &a, &b), 1000);
    assert_eq!(
        served_by(&service, &[&a, &b], "fast", Some("s1"), 0),
        0,
        "s1 binds to A"
    );
    // A fails with a 500 attributed to the account: the request moves to B before commitment.
    a.push(Reply::Json(500, BOOM.into()));
    assert_done(&ask(&service, "fast", Some("s1"), 1));
    assert_eq!((a.seen().len(), b.seen().len()), (2, 1));
    thread::sleep(COOL);
    for n in 2..5 {
        assert_eq!(
            served_by(&service, &[&a, &b], "fast", Some("s1"), n),
            1,
            "s1 stays on B"
        );
    }
    // s3 binds to A; A fails and the request rebinds s3 to B, which fails too. B's failure
    // releases that binding, so once both recovered s3 starts again in tier order on A instead
    // of returning to B.
    assert_eq!(
        served_by(&service, &[&a, &b], "fast", Some("s3"), 5),
        0,
        "s3 binds to A"
    );
    a.push(Reply::Json(500, BOOM.into()));
    b.push(Reply::Json(500, BOOM.into()));
    let reply = ask(&service, "fast", Some("s3"), 6);
    assert_eq!(reply.status, 500, "{}", reply.body);
    thread::sleep(COOL);
    assert_eq!(
        served_by(&service, &[&a, &b], "fast", Some("s3"), 7),
        0,
        "the failed binding is gone"
    );
}

#[test]
fn bound_account_out_of_prefix_scope_is_not_inherited() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let prefixed = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast"))],
        &[("prefix", "team-a")],
    );
    let routing = "routing:\n  session-affinity: true\n  providers:\n    order: [up-b, up-a]\n";
    let service = serve(&format!("{routing}{}", upstreams(&[prefixed, up_b(&b)])), 1000);
    assert_eq!(
        served_by(&service, &[&a, &b], "fast", Some("s1"), 0),
        1,
        "s1 binds to B"
    );
    assert_eq!(
        served_by(&service, &[&a, &b], "team-a/fast", Some("s1"), 1),
        0,
        "the A-only path does not inherit B"
    );
    // The prefixed route's pick does not take over the bare route's binding.
    assert_eq!(
        served_by(&service, &[&a, &b], "fast", Some("s1"), 2),
        1,
        "s1 keeps B on the bare route"
    );
}

/// Two growing rounds of one conversation: the second carries the first's full history.
fn rounds() -> [String; 2] {
    let first = json!([{"role":"user","content":"plan a trip to the coast"}]);
    let second = json!([
        {"role":"user","content":"plan a trip to the coast"},
        {"role":"assistant","content":"Hello"},
        {"role":"user","content":"and keep the budget small"}
    ]);
    [first, second].map(|messages| json!({"model":"fast","stream":true,"messages":messages}).to_string())
}

#[test]
fn conversation_without_session_header_binds_by_prefix() {
    let routing = "routing:\n  strategy: round-robin\n  session-affinity: true\n";
    // A control key: both rounds reach the same target although round-robin would move on.
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two(routing, &a, &b), 1000);
    let mut hits = Vec::new();
    for round in rounds() {
        let before = (a.seen().len(), b.seen().len());
        assert_done(&post_with(service.port, Some(CLIENT_KEY), &[], &round));
        hits.push(usize::from(b.seen().len() > before.1));
        assert_eq!(a.seen().len() + b.seen().len(), before.0 + before.1 + 1);
    }
    assert_eq!(hits[0], hits[1], "both rounds on one target: {hits:?}");
    // A conversation without user text has no derived session (Go `DeriveID` needs user
    // input), so only its prefix binding keeps the rounds together, and without the prefix
    // binding round-robin moves on.
    let textless = [
        json!([{"role":"user","content":""},{"role":"assistant","content":"x"}]),
        json!([
            {"role":"user","content":""},
            {"role":"assistant","content":"x"},
            {"role":"assistant","content":"Hello"},
            {"role":"user","content":"budget"}
        ]),
    ]
    .map(|messages| json!({"model":"fast","stream":true,"messages":messages}).to_string());
    let mut hits = Vec::new();
    for round in &textless {
        let before = b.seen().len();
        assert_done(&post_with(service.port, Some(CLIENT_KEY), &[], round));
        hits.push(usize::from(b.seen().len() > before));
    }
    assert_eq!(hits[0], hits[1], "no derived session, one prefix: {hits:?}");
    // Open access (anonymous): no prefix binding (an empty caller scope),
    // but the derived session (Go `DeriveID`, from the first user input with an empty caller
    // scope) still names both rounds alike, so they stay on one target.
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let mut open = Service::configured(false, &two(routing, &a, &b));
    open.start();
    let mut hits = Vec::new();
    for round in rounds() {
        let before = b.seen().len();
        assert_done(&post_with(open.port, None, &[], &round));
        hits.push(usize::from(b.seen().len() > before));
    }
    assert_eq!(hits[0], hits[1], "anonymous rounds share a derived session: {hits:?}");
}
