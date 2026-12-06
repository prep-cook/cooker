//! Fail-first end-to-end tests of the second vertical slice
//! (openspec/changes/reorganize-dataflow-architecture/slice-2-plan.md §6.1): one public route
//! name served by several OpenAI-compatible targets, account prefixes, the default and the
//! explicit distribution, session stickiness, failover before commitment with one charge per
//! attempt, and the per-route `load-balancers` list.
//!
//! Like `slice_chat.rs`, every test drives a spawned `cooker` child process over HTTP and
//! observes only HTTP, the request log and quota.json. The helpers are slice 1's, shared by
//! module path. Each mock target is its own [`Mock`] on its own port.
//!
//! Observable surface these tests fix beyond slice 1 (slice-2-plan.md §3 R10, §4):
//! - One request-log line per attempt, `key=value` fields as in slice 1 plus `attempt=<n>`
//!   (1-based, the same `request_id` for every attempt of one request) and the selection
//!   result as one of the values `sticky`, `fresh` or `rebind`; `target=<entry>/<model>`
//!   names the entry and the upstream model the attempt was sent with.
//! - `X-Ck-Routed-Provider: <entry name>` when `routing.providers` sets `order` or `exclude`,
//!   and on `load-balancers` routes.
//! - Timing: a 429 without a stated reset cools an account for 1 s (old `quota_backoff`), a
//!   5xx for `routing.cooldown.transient-error-cooldown-seconds: 1`; [`COOL`] waits past it.

use std::collections::BTreeSet;
use std::thread;
use std::time::Duration;

#[allow(dead_code)]
#[path = "slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "slice_chat/mock.rs"]
mod mock;
#[allow(dead_code)]
#[path = "slice_chat/service.rs"]
mod service;

use http::{Response, assert_done, assert_error, header, post_with};
use mock::{Mock, Reply, chunk, sse, usage_chunk};
use serde_json::json;
use service::{Service, field, number, upstream_body};

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const CLIENT_KEY: &str = "demo-key";
const UNINITIALIZED_KEY: &str = "other-key";
const LEGACY_KEY: &str = "legacy-key";
const UPSTREAM_KEY: &str = "sk-mock-upstream";
const WAIT: Duration = Duration::from_secs(15);

const KEY_A: &str = "sk-mock-a";
const KEY_A1: &str = "sk-mock-a1";
const KEY_A2: &str = "sk-mock-a2";
const KEY_B: &str = "sk-mock-b";
const KEY_C: &str = "sk-mock-c";
const KEY_D: &str = "sk-mock-d";
const KEY_E: &str = "sk-mock-e";
/// Past the first 429 backoff (1 s) and the configured 1 s transient cooldown.
const COOL: Duration = Duration::from_millis(1500);
const SLOW_DOWN: &str = r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#;
const BOOM: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

// ---------------------------------------------------------------------------------------
// Configuration

/// One `api-keys.openai-compatibility` entry. `models` are `(name, alias)`; `extra` are
/// further entry keys such as `prefix` or `disabled`.
fn entry(name: &str, mock: &Mock, keys: &[&str], models: &[(&str, Option<&str>)], extra: &[(&str, &str)]) -> String {
    let mut text = format!("    - name: {name}\n      base-url: {}\n", mock.base_url());
    for (key, value) in extra {
        text.push_str(&format!("      {key}: {value}\n"));
    }
    text.push_str("      keys:\n");
    for key in keys {
        text.push_str(&format!("        - api-key: {key}\n"));
    }
    text.push_str("      models:\n");
    for (model, alias) in models {
        text.push_str(&format!("        - name: {model}\n"));
        if let Some(alias) = alias {
            text.push_str(&format!("          alias: {alias}\n"));
        }
    }
    text
}

fn upstreams(entries: &[String]) -> String {
    format!("api-keys:\n  openai-compatibility:\n{}", entries.concat())
}

/// `up-a`: mock A, upstream model `model-a`, public name `fast`.
fn up_a(mock: &Mock) -> String {
    entry("up-a", mock, &[KEY_A], &[("model-a", Some("fast"))], &[])
}

/// `up-b`: mock B, upstream model `model-b`, public name `fast`.
fn up_b(mock: &Mock) -> String {
    entry("up-b", mock, &[KEY_B], &[("model-b", Some("fast"))], &[])
}

/// `routing` followed by the two standard entries.
fn two(routing: &str, a: &Mock, b: &Mock) -> String {
    format!("{routing}{}", upstreams(&[up_a(a), up_b(b)]))
}

const ORDER: &str = "routing:\n  providers:\n    order: [up-a, up-b]\n";
const ROUND_ROBIN: &str = "routing:\n  strategy: round-robin\n";

/// A service with the slice-1 access section, `demo` initialized to `tokens` and `tail`.
fn serve(tail: &str, tokens: u64) -> Service {
    let mut service = Service::configured(true, tail);
    service.quota_init(tokens);
    service.start();
    service
}

// ---------------------------------------------------------------------------------------
// Requests

/// A streaming Chat request for `model` whose first user message is unique to `n`, so the
/// conversation-prefix (LCP) binding that is on by default never joins two of them.
fn body(model: &str, n: usize) -> String {
    json!({"model":model,"stream":true,"messages":[{"role":"user","content":format!("question {n}")}]}).to_string()
}

fn ask(service: &Service, model: &str, session: Option<&str>, n: usize) -> Response {
    let headers: Vec<(&str, &str)> = session.map(|s| ("X-Session-ID", s)).into_iter().collect();
    post_with(service.port, Some(CLIENT_KEY), &headers, &body(model, n))
}

/// Sends one request and returns how many requests each mock received for it.
fn spread(service: &Service, mocks: &[&Mock], model: &str, session: Option<&str>, n: usize) -> Vec<usize> {
    let before: Vec<usize> = mocks.iter().map(|m| m.seen().len()).collect();
    assert_done(&ask(service, model, session, n));
    mocks
        .iter()
        .zip(before)
        .map(|(m, before)| m.seen().len() - before)
        .collect()
}

/// Sends one request that one mock must serve alone, and returns that mock's index.
fn served_by(service: &Service, mocks: &[&Mock], model: &str, session: Option<&str>, n: usize) -> usize {
    let deltas = spread(service, mocks, model, session, n);
    let hit: Vec<usize> = (0..deltas.len()).filter(|&i| deltas[i] > 0).collect();
    assert!(
        hit.len() == 1 && deltas[hit[0]] == 1,
        "one mock, once: {deltas:?}\n{}",
        service.log()
    );
    hit[0]
}

/// The `Authorization` header of a mock's last request.
fn last_auth(mock: &Mock) -> String {
    mock.seen().last().and_then(|s| s.auth.clone()).unwrap_or_default()
}

fn sent_models(mock: &Mock) -> Vec<String> {
    mock.seen()
        .iter()
        .map(|s| upstream_body(s)["model"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn routed(reply: &Response) -> Option<String> {
    header(&reply.head, "x-ck-routed-provider")
}

// ---------------------------------------------------------------------------------------
// The request log

/// The attempt lines of `demo`, waiting until there are at least `count`.
fn attempts(service: &Service, count: usize) -> Vec<String> {
    service.wait_lines("demo", count);
    service
        .lines("demo")
        .into_iter()
        .filter(|l| l.contains("attempt="))
        .collect()
}

/// The selection result of an attempt line: the value `sticky`, `fresh` or `rebind`.
fn selection(line: &str) -> Option<String> {
    line.split_whitespace()
        .filter_map(|token| {
            token
                .split_once('=')
                .map(|(_, v)| v.trim_matches(|c| c == '"' || c == ','))
        })
        .find(|v| matches!(*v, "sticky" | "fresh" | "rebind"))
        .map(str::to_owned)
}

fn target(line: &str) -> String {
    field(line, "target").unwrap_or_else(|| panic!("no target in {line}"))
}

fn request_id(line: &str) -> String {
    field(line, "request_id").unwrap_or_else(|| panic!("no request_id in {line}"))
}

// ---------------------------------------------------------------------------------------
// §6.1, main table

#[test]
fn one_route_name_merges_candidates_from_two_targets() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two(ROUND_ROBIN, &a, &b), 1000);
    for n in 0..40 {
        assert_done(&ask(&service, "fast", None, n));
    }
    let (seen_a, seen_b) = (a.seen(), b.seen());
    assert!(
        !seen_a.is_empty() && !seen_b.is_empty(),
        "both targets serve: A {} B {}",
        seen_a.len(),
        seen_b.len()
    );
    for (seen, model, key) in [(&seen_a, "model-a", KEY_A), (&seen_b, "model-b", KEY_B)] {
        for s in seen.iter() {
            assert_eq!(upstream_body(s)["model"], model);
            assert_eq!(s.auth.as_deref(), Some(format!("Bearer {key}").as_str()));
            assert!(!s.body.contains(CLIENT_KEY), "the client key never reaches an upstream");
        }
    }
    let targets: BTreeSet<String> = attempts(&service, 40).iter().map(|l| target(l)).collect();
    assert_eq!(
        targets,
        BTreeSet::from(["up-a/model-a".to_owned(), "up-b/model-b".to_owned()])
    );
}

#[test]
fn public_alias_sends_the_targets_own_model_name() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two(ROUND_ROBIN, &a, &b), 1000);
    for n in 0..10 {
        let reply = ask(&service, "fast", None, n);
        assert_done(&reply);
    }
    let sent = sent_models(&b);
    assert!(!sent.is_empty(), "B served some of the requests");
    assert!(sent.iter().all(|m| m == "model-b"), "{sent:?}");
}

/// The `model` of every streamed chunk.
fn data_models(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|chunk| chunk["model"].as_str().map(str::to_owned))
        .collect()
}

/// A force-mapped alias is the model the client sees, streamed and buffered (lane L4: the old
/// arm's `rewrite_model`, 546ca49d dispatch.rs:1406,1775); without `force-mapping` the
/// upstream's own model reaches the client.
#[test]
fn force_mapped_alias_is_the_response_model_the_client_sees() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let forced = entry("up-a", &a, &[KEY_A], &[("model-a", Some("fast"))], &[]).replace(
        "          alias: fast\n",
        "          alias: fast\n          force-mapping: true\n",
    );
    let plain = entry("up-b", &b, &[KEY_B], &[("model-b", Some("slow"))], &[]);
    let service = serve(&upstreams(&[forced, plain]), 1000);

    let reply = ask(&service, "fast", None, 1);
    assert_done(&reply);
    let models = data_models(&reply.body);
    assert!(!models.is_empty() && models.iter().all(|m| m == "fast"), "{models:?}");
    assert_eq!(sent_models(&a), ["model-a"]);

    let buffered = json!({"model":"fast","messages":[{"role":"user","content":"question 2"}]}).to_string();
    let reply = post_with(service.port, Some(CLIENT_KEY), &[], &buffered);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["model"], "fast", "{}", reply.body);

    let reply = ask(&service, "slow", None, 3);
    assert_done(&reply);
    let models = data_models(&reply.body);
    assert!(
        !models.is_empty() && models.iter().all(|m| m == "up-model"),
        "{models:?}"
    );
}

#[test]
fn alias_pool_rotates_the_upstream_model() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let pool = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a1", Some("fast")), ("model-a2", Some("fast"))],
        &[],
    );
    let other = entry("up-b", &b, &[KEY_B], &[("model-b", Some("other"))], &[]);
    let service = serve(&upstreams(&[pool, other]), 1000);
    for n in 0..4 {
        assert_done(&ask(&service, "fast", None, n));
    }
    let sent = sent_models(&a);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(
        sent.iter().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from(["model-a1".to_owned(), "model-a2".to_owned()])
    );
    assert!(
        sent.windows(2).all(|w| w[0] != w[1]),
        "turns through the pool: {sent:?}"
    );
    assert!(b.seen().is_empty());
}

#[test]
fn account_prefix_limits_the_target_set() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let prefixed = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("prefix", "team-b")],
    );
    let service = serve(&format!("{ROUND_ROBIN}{}", upstreams(&[up_a(&a), prefixed])), 1000);
    // The bare name still reaches both targets.
    for n in 0..10 {
        assert_done(&ask(&service, "fast", None, n));
    }
    assert!(!a.seen().is_empty() && !b.seen().is_empty());
    let a_count = a.seen().len();
    // The prefixed name reaches B only.
    for n in 10..20 {
        assert_eq!(served_by(&service, &[&a, &b], "team-b/fast", None, n), 1);
    }
    // B fails: the request stays in scope, and while B cools the answer is local. The old
    // service's shape, observed on 546ca49d with this config (merge step M4): B's own 429,
    // then 503 `auth_not_found` naming only B, without Retry-After.
    b.push(Reply::Json(429, SLOW_DOWN.into()));
    let reply = ask(&service, "team-b/fast", None, 20);
    assert_eq!(reply.status, 429, "{}", reply.body);
    let reply = ask(&service, "team-b/fast", None, 21);
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert_eq!(
        reply.json()["error"]["message"],
        "auth_not_found: no auth available (providers=openai-compatible-up-b, model=team-b/fast)",
        "{}",
        reply.body
    );
    assert!(header(&reply.head, "retry-after").is_none(), "{}", reply.head);
    assert_eq!(a.seen().len(), a_count, "A never received a prefixed request");
}

#[test]
fn force_model_prefix_hides_the_bare_name() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let prefixed = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("prefix", "team-b")],
    );
    let routing = "routing:\n  force-model-prefix: true\n";
    let service = serve(&format!("{routing}{}", upstreams(&[up_a(&a), prefixed])), 1000);
    for n in 0..10 {
        assert_eq!(served_by(&service, &[&a, &b], "fast", None, n), 0);
    }
    for n in 10..15 {
        assert_eq!(served_by(&service, &[&a, &b], "team-b/fast", None, n), 1);
    }
    assert!(sent_models(&b).iter().all(|m| m == "model-b"));
}

#[test]
fn explicit_order_uses_the_first_available_tier() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two(ORDER, &a, &b), 1000);
    for n in 0..20 {
        let reply = ask(&service, "fast", None, n);
        assert_done(&reply);
        assert_eq!(routed(&reply).as_deref(), Some("up-a"), "{}", reply.head);
    }
    assert_eq!(a.seen().len(), 20);
    assert!(b.seen().is_empty());
}

#[test]
fn ordered_targets_fail_over_and_send_the_fallback_model() {
    let (a, b) = (
        Mock::start(vec![Reply::Json(429, SLOW_DOWN.into())]),
        Mock::start(vec![]),
    );
    let service = serve(&two(ORDER, &a, &b), 1000);
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!(a.seen().len(), 1, "A was tried once");
    assert_eq!(sent_models(&b), ["model-b"]);
    let lines = attempts(&service, 2);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(number(&lines[0], "attempt"), 1, "{lines:?}");
    assert_eq!(number(&lines[1], "attempt"), 2, "{lines:?}");
    assert_eq!(request_id(&lines[0]), request_id(&lines[1]), "one request");
    assert_eq!(target(&lines[0]), "up-a/model-a");
    assert_eq!(target(&lines[1]), "up-b/model-b");
    // With cooling disabled the failed A stays available, and the request still moves on to
    // B instead of trying A again (546ca49d answered the same, observed in merge step M5).
    let (a, b) = (Mock::start(vec![Reply::Json(500, BOOM.into())]), Mock::start(vec![]));
    let routing = "routing:\n  providers:\n    order: [up-a, up-b]\n  cooldown:\n    disable-cooling: true\n";
    let service = serve(&two(routing, &a, &b), 1000);
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "A once, then B");
}

#[test]
fn cooling_target_is_skipped_until_it_recovers() {
    let (a, b) = (
        Mock::start(vec![Reply::Json(429, SLOW_DOWN.into())]),
        Mock::start(vec![]),
    );
    let service = serve(&two(ORDER, &a, &b), 1000);
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1));
    // Within the 1 s cooldown the next request goes straight to B.
    assert_eq!(served_by(&service, &[&a, &b], "fast", None, 1), 1);
    thread::sleep(COOL);
    // A new request without a session returns to the first tier.
    assert_eq!(served_by(&service, &[&a, &b], "fast", None, 2), 0);
}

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
    // of returning to B (546ca49d answered the same, observed in M5).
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
    // The prefixed route's pick does not take over the bare route's binding (546ca49d answered
    // the same, observed in M5).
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
    // input), so only its prefix binding keeps the rounds together; 546ca49d does the same
    // (observed in merge step M5), and without the prefix binding round-robin moves on.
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
    // Open access (anonymous): no prefix binding (`lcp.rs:796-801`, an empty caller scope),
    // but the derived session (Go `DeriveID`, from the first user input with an empty caller
    // scope) still names both rounds alike, so they stay on one target; 546ca49d does the
    // same with this config (observed in merge step M4).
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

/// A's answer: a usage-only chunk (total 3), then the connection resets before any content.
fn usage_then_reset() -> Reply {
    Reply::Sse {
        events: vec![usage_chunk(1, 2, 3)],
        hold_before: None,
        truncate: true,
    }
}

fn charges(lines: &[String]) -> Vec<u64> {
    lines.iter().map(|l| number(l, "charged")).collect()
}

#[test]
fn each_attempt_is_charged_once_across_failover() {
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![sse(Some(7))]));
    let service = serve(&two(ORDER, &a, &b), 100);
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1));
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7], "{lines:?}");
    service.wait_remaining(90);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(service.remaining(), 90, "charged exactly once per attempt");
    // The client's completion waits for the committed attempt's debit, not the failed one's:
    // B's long stream takes the balance of 10 to 0 (3 + 7), so a request right after the
    // client read `[DONE]` is refused. B's usage reader starts only after its producer ended,
    // so without the committed attempt's gate the client reads `[DONE]` first.
    let mut events = vec![chunk("Hel", false)];
    events.extend((0..3000).map(|_| chunk("a", false)));
    events.push(chunk("", true));
    events.push(usage_chunk(5, 2, 7));
    events.push("[DONE]".into());
    let long = Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    };
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![long]));
    let service = serve(&two(ORDER, &a, &b), 10);
    assert_done(&ask(&service, "fast", None, 0));
    assert_error(&ask(&service, "fast", None, 1), 429, "insufficient_quota");
    assert_eq!(
        (a.seen().len(), b.seen().len()),
        (1, 1),
        "the refused request sent nothing"
    );
}

#[test]
fn fallback_after_a_failed_attempt_exhausts_the_balance() {
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![sse(Some(7))]));
    let service = serve(&two(ORDER, &a, &b), 1);
    // The first attempt's 3 takes the balance to 0; the admitted request still finishes.
    assert_done(&ask(&service, "fast", None, 0));
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7], "{lines:?}");
    service.wait_remaining(0);
    assert_error(&ask(&service, "fast", None, 1), 429, "insufficient_quota");
    assert_eq!(
        (a.seen().len(), b.seen().len()),
        (1, 1),
        "no upstream saw the refused request"
    );
}

#[test]
fn storage_fault_after_admission_lets_the_fallback_finish() {
    let held = Reply::Sse {
        events: match sse(Some(7)) {
            Reply::Sse { events, .. } => events,
            _ => unreachable!(),
        },
        hold_before: Some(0),
        truncate: false,
    };
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![held]));
    let service = serve(&two(ORDER, &a, &b), 100);
    // No fault yet: R1 is admitted; the save of its first attempt's charge then fails.
    service.make_data_read_only(true);
    let port = service.port;
    let r1 = thread::spawn(move || post_with(port, Some(CLIENT_KEY), &[], &body("fast", 0)));
    service.wait_probe(503, WAIT);
    let probe = service.post(CLIENT_KEY, "{");
    assert_error(&probe, 503, "quota_storage_unavailable");
    b.release();
    assert_done(&r1.join().unwrap());
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7], "{lines:?}");
    service.make_data_read_only(false);
    service.wait_probe(400, Duration::from_secs(40));
    service.wait_remaining(90);
}

#[test]
fn no_failover_after_commitment() {
    let committed = Reply::Sse {
        events: vec![chunk("Hel", false), usage_chunk(1, 2, 3)],
        hold_before: None,
        truncate: true,
    };
    let (a, b) = (Mock::start(vec![committed]), Mock::start(vec![]));
    let service = serve(&two(ORDER, &a, &b), 100);
    let reply = ask(&service, "fast", None, 0);
    assert_eq!(reply.status, 200, "committed at the first chunk: {}", reply.body);
    assert!(!reply.body.contains("[DONE]"), "{}", reply.body);
    let last = reply.body.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(
        last.starts_with(r#"data: {"error""#),
        "ends with an error frame: {last}"
    );
    assert!(b.seen().is_empty(), "no failover after commitment");
    service.wait_remaining(97);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(service.revision(), 2, "A's usage settled once");
    assert_eq!(service.lines("demo").len(), 1, "one attempt");
}

#[test]
fn exhausted_candidates_answer_like_the_old_service() {
    // Both accounts in a 429 cooldown: the local cooldown answer, as the old
    // `Failure::Cooldown` text (dispatch.rs:278-310@546ca49d) in the OpenAI envelope
    // (errors.rs:49-89) with `Retry-After`. Two providers, so no `provider` member. The
    // body is the bytes 546ca49d sends for this config (observed in merge step M4), member
    // order included.
    let slow = || Reply::Json(429, SLOW_DOWN.into());
    let (a, b) = (Mock::start(vec![slow()]), Mock::start(vec![slow()]));
    let service = serve(&two("", &a, &b), 1000);
    let first = ask(&service, "fast", None, 0);
    assert_eq!(first.status, 429, "{}", first.body);
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "both tried");
    let reply = ask(&service, "fast", None, 1);
    assert_eq!(reply.status, 429, "{}", reply.body);
    assert_eq!(
        header(&reply.head, "retry-after").as_deref(),
        Some("1"),
        "{}",
        reply.head
    );
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"All credentials for model fast are cooling down (last error: rate_limit_error: slow down)","type":"rate_limit_error","param":null,"code":"model_cooldown","reset_seconds":1,"last_upstream_error":"rate_limit_error: slow down","reset_time":"1s","model":"fast"}}"#
    );
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "a local answer");
    // Both cooling after a 5xx (not a quota cooldown): 503 `auth_unavailable`
    // (`unavailable_text`, dispatch.rs:336-357@546ca49d).
    let boom = || Reply::Json(500, BOOM.into());
    let (a, b) = (Mock::start(vec![boom()]), Mock::start(vec![boom()]));
    let routing = "routing:\n  cooldown:\n    transient-error-cooldown-seconds: 1\n";
    let service = serve(&two(routing, &a, &b), 1000);
    let first = ask(&service, "fast", None, 0);
    assert_ne!(first.status, 200, "{}", first.body);
    let reply = ask(&service, "fast", None, 1);
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert!(header(&reply.head, "retry-after").is_some(), "{}", reply.head);
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"auth_unavailable: no auth available (providers=openai-compatible-up-a,openai-compatible-up-b, model=fast; last upstream error: server_error: boom)","type":"server_error","param":null,"code":null}}"#
    );
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "a local answer");
}

#[test]
fn unknown_model_is_refused_without_an_upstream_call() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two("", &a, &b), 1000);
    let reply = ask(&service, "nope", None, 0);
    assert_error(&reply, 400, "model_not_found");
    assert_eq!(reply.json()["error"]["message"], "unknown provider for model nope");
    assert!(a.seen().is_empty() && b.seen().is_empty());
}

/// Old `route` (`check_route_only`, dispatch.rs:423-434@546ca49d): an image-only model is
/// refused on the Chat route with 503, a speech-only one with 400, before any upstream call.
#[test]
fn image_and_speech_only_models_are_refused_on_the_chat_route() {
    let a = Mock::start(vec![]);
    let models = [("model-a", Some("gpt-image-2")), ("model-a", Some("grok-tts"))];
    let service = serve(&upstreams(&[entry("up-a", &a, &[KEY_A], &models, &[])]), 1000);
    let image = ask(&service, "gpt-image-2", None, 0);
    assert_eq!(image.status, 503, "{}", image.body);
    assert_eq!(
        image.json()["error"]["message"],
        "model gpt-image-2 is only supported on /v1/images/generations and /v1/images/edits"
    );
    let speech = ask(&service, "grok-tts", None, 1);
    assert_eq!(speech.status, 400, "{}", speech.body);
    assert_eq!(
        speech.json()["error"]["message"],
        "model grok-tts is only supported on /v1/audio/speech and /v1/tts"
    );
    assert!(a.seen().is_empty());
}

#[test]
fn disabled_entry_is_never_selected() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let disabled = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("disabled", "true")],
    );
    let service = serve(&upstreams(&[up_a(&a), disabled]), 1000);
    for n in 0..20 {
        assert_eq!(served_by(&service, &[&a, &b], "fast", None, n), 0);
    }
}

#[path = "slice_route/obs1_chat.rs"]
mod obs1_chat;

#[test]
fn slice_one_config_still_serves() {
    // docs/examples/slice-1.yaml as written; only the three host-specific values (listen
    // port, quota directory, mock address) are replaced so the test runs beside others.
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/slice-1.yaml")).unwrap();
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = Service::with_config(|port, data| {
        let mut out = text.clone();
        for (from, to) in [
            ("port: 9100", format!("port: {port}")),
            ("/var/tmp/cooker-slice1/data", data.display().to_string()),
            ("http://127.0.0.1:18081/v1", mock.base_url()),
        ] {
            assert_eq!(out.matches(from).count(), 1, "{from}");
            out = out.replace(from, &to);
        }
        out
    });
    service.quota_init(100);
    service.start();
    assert_done(&service.post(CLIENT_KEY, &http::chat_with_usage()));
    assert_eq!(upstream_body(&mock.seen()[0])["model"], "up-model");
    service.wait_remaining(93);
}

#[test]
fn secrets_and_sessions_stay_out_of_logs() {
    const SESSION: &str = "session-secret-7f3a";
    let (a, b) = (
        Mock::start(vec![Reply::Json(429, SLOW_DOWN.into())]),
        Mock::start(vec![]),
    );
    let routing = "routing:\n  session-affinity: true\n  providers:\n    order: [up-a, up-b]\n";
    let service = serve(&two(routing, &a, &b), 1000);
    for n in 0..3 {
        assert_done(&ask(&service, "fast", Some(SESSION), n));
    }
    let lines = attempts(&service, 4);
    assert!(lines.iter().any(|l| number(l, "attempt") == 2), "{lines:?}");
    for line in &lines {
        number(line, "attempt");
        assert!(selection(line).is_some(), "a selection result: {line}");
    }
    let log = service.log();
    for secret in [CLIENT_KEY, KEY_A, KEY_B, SESSION] {
        assert!(!log.contains(secret), "{secret} in the log:\n{log}");
    }
}

// ---------------------------------------------------------------------------------------
// §6.1, the unset defaults (§4.1). Requests without a session header each carry their own
// first user message, so the conversation-prefix binding that is on by default never joins
// two of them.

#[test]
fn unset_strategy_and_affinity_are_random_and_sticky() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two("", &a, &b), 1000);
    let order: Vec<usize> = (0..40)
        .map(|n| served_by(&service, &[&a, &b], "fast", None, n))
        .collect();
    // Under a uniform random pick, all 40 on one side has probability 2 * 2^-40 = 2^-39, and
    // a strict alternation (what round-robin gives) has the same 2^-39: together below 1e-11.
    assert!(order.contains(&0) && order.contains(&1), "both targets: {order:?}");
    assert!(
        !order.windows(2).all(|w| w[0] != w[1]),
        "not a strict alternation: {order:?}"
    );
    let first = served_by(&service, &[&a, &b], "fast", Some("s1"), 40);
    for n in 41..50 {
        assert_eq!(served_by(&service, &[&a, &b], "fast", Some("s1"), n), first, "s1 stays");
    }
}

#[test]
fn explicit_round_robin_without_affinity_keeps_old_behaviour() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let routing = "routing:\n  strategy: round-robin\n  session-affinity: false\n";
    let service = serve(&two(routing, &a, &b), 1000);
    let order: Vec<usize> = (0..6)
        .map(|n| served_by(&service, &[&a, &b], "fast", Some("s1"), n))
        .collect();
    assert!(
        order.windows(2).all(|w| w[0] != w[1]),
        "strict A/B alternation: {order:?}"
    );
}

#[test]
fn explicit_soonest_reset_keeps_old_behaviour() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let two_keys = entry("up-a", &a, &[KEY_A1, KEY_A2], &[("model-a", Some("fast"))], &[]);
    let routing = "routing:\n  strategy: soonest-reset\n  session-affinity: false\n";
    let service = serve(&format!("{routing}{}", upstreams(&[two_keys, up_b(&b)])), 1000);
    let mut keys = Vec::new();
    for n in 0..6 {
        assert_eq!(
            served_by(&service, &[&a, &b], "fast", None, n),
            0,
            "the first provider group only"
        );
        keys.push(last_auth(&a));
    }
    // One probe per account with no known reset, then the equal ranks take turns.
    assert_ne!(keys[0], keys[1], "each account probed once first: {keys:?}");
    assert!(keys.windows(2).all(|w| w[0] != w[1]), "equal ranks rotate: {keys:?}");
    assert!(b.seen().is_empty());
}

// ---------------------------------------------------------------------------------------
// §6.1, `load-balancers` (§4.2): `fast` is `[up-a/*, up-b/fast, up-c/model-c-fast]`, and
// `up-c` (mock C) exposes `model-c-fast` under its own name.

const LB: &str = "load-balancers:\n  - name: fast\n    targets: [up-a/*, up-b/fast, up-c/model-c-fast]\n";

fn up_c(mock: &Mock) -> String {
    entry("up-c", mock, &[KEY_C], &[("model-c-fast", None)], &[])
}

/// `routing`, the standard load balancer and `entries`.
fn balanced(routing: &str, entries: &[String]) -> String {
    format!("{routing}{LB}{}", upstreams(entries))
}

fn three() -> (Mock, Mock, Mock) {
    (Mock::start(vec![]), Mock::start(vec![]), Mock::start(vec![]))
}

#[test]
fn load_balancer_uses_targets_left_to_right() {
    let (a, b, c) = three();
    let service = serve(&balanced("", &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    for n in 0..20 {
        let before = a.seen().len();
        let reply = ask(&service, "fast", None, n);
        assert_done(&reply);
        assert_eq!(a.seen().len(), before + 1, "A serves");
        assert_eq!(routed(&reply).as_deref(), Some("up-a"), "{}", reply.head);
    }
    assert!(sent_models(&a).iter().all(|m| m == "model-a"));
    assert!(b.seen().is_empty() && c.seen().is_empty());
}

#[test]
fn star_target_means_the_route_name() {
    let (a, b, c) = three();
    let with_other = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast")), ("model-a2", Some("other"))],
        &[],
    );
    let service = serve(&balanced("", &[with_other, up_b(&b), up_c(&c)]), 1000);
    for n in 0..20 {
        assert_done(&ask(&service, "fast", None, n));
    }
    let sent = sent_models(&a);
    assert_eq!(sent.len(), 20);
    assert!(sent.iter().all(|m| m == "model-a"), "never model-a2: {sent:?}");
}

#[test]
fn load_balancer_falls_through_to_each_tiers_model() {
    let (a, b, c) = three();
    let service = serve(&balanced("", &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    let slow = || Reply::Json(429, SLOW_DOWN.into());
    // R1: A fails, the same request moves to the second tier and sends B's model.
    a.push(slow());
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!(sent_models(&b), ["model-b"]);
    // R2: A cools and B fails: the third tier with C's model.
    b.push(slow());
    assert_done(&ask(&service, "fast", None, 1));
    // R3: A and B both cool: straight to C.
    assert_done(&ask(&service, "fast", None, 2));
    assert_eq!(sent_models(&c), ["model-c-fast", "model-c-fast"]);
    assert_eq!((a.seen().len(), b.seen().len()), (1, 2));
    let lines = attempts(&service, 5);
    let mut requests: Vec<(String, Vec<(u64, String)>)> = Vec::new();
    for line in &lines {
        let id = request_id(line);
        let step = (number(line, "attempt"), target(line));
        match requests.iter_mut().find(|(r, _)| *r == id) {
            Some((_, steps)) => steps.push(step),
            None => requests.push((id, vec![step])),
        }
    }
    let steps: Vec<Vec<(u64, String)>> = requests.into_iter().map(|(_, s)| s).collect();
    let s = |n: u64, t: &str| (n, t.to_owned());
    assert_eq!(
        steps,
        [
            vec![s(1, "up-a/model-a"), s(2, "up-b/model-b")],
            vec![s(1, "up-b/model-b"), s(2, "up-c/model-c-fast")],
            vec![s(1, "up-c/model-c-fast")],
        ],
        "{lines:?}"
    );
}

/// `up-a` with two keys, each a separate account in the first tier.
fn up_a_two_keys(mock: &Mock, models: &[(&str, Option<&str>)]) -> String {
    entry("up-a", mock, &[KEY_A1, KEY_A2], models, &[])
}

#[test]
fn load_balancer_tier_is_random_and_sticky() {
    let (a, b, c) = three();
    let tail = balanced(
        "",
        &[up_a_two_keys(&a, &[("model-a", Some("fast"))]), up_b(&b), up_c(&c)],
    );
    let service = serve(&tail, 1000);
    let mut keys = BTreeSet::new();
    for n in 0..40 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", None, n), 0);
        keys.insert(last_auth(&a));
    }
    // Uniform random over two keys: one key 40 times has probability 2 * 2^-40 = 2^-39.
    assert_eq!(keys.len(), 2, "both accounts of the tier: {keys:?}");
    assert_done(&ask(&service, "fast", Some("s1"), 40));
    let bound = last_auth(&a);
    for n in 41..60 {
        assert_done(&ask(&service, "fast", Some("s1"), n));
        assert_eq!(last_auth(&a), bound, "s1 keeps its account");
    }
    assert!(b.seen().is_empty() && c.seen().is_empty());
}

/// `up-a` (two keys) and `up-b` both also expose `slow`, an ordinary route.
fn with_slow(a: &Mock, b: &Mock, c: &Mock) -> Vec<String> {
    vec![
        up_a_two_keys(a, &[("model-a", Some("fast")), ("model-a-slow", Some("slow"))]),
        entry(
            "up-b",
            b,
            &[KEY_B],
            &[("model-b", Some("fast")), ("model-b-slow", Some("slow"))],
            &[],
        ),
        up_c(c),
    ]
}

/// The credentials that served the `slow` requests so far.
fn slow_accounts(a: &Mock, b: &Mock) -> BTreeSet<String> {
    a.seen()
        .iter()
        .chain(b.seen().iter())
        .filter(|s| upstream_body(s)["model"].as_str().is_some_and(|m| m.ends_with("-slow")))
        .filter_map(|s| s.auth.clone())
        .collect()
}

#[test]
fn load_balancer_tier_ignores_global_strategy() {
    let (a, b, c) = three();
    let routing = "routing:\n  strategy: fill-first\n";
    let service = serve(&balanced(routing, &with_slow(&a, &b, &c)), 1000);
    let mut keys = BTreeSet::new();
    for n in 0..40 {
        let session = format!("s{n}");
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", Some(&session), n), 0);
        keys.insert(last_auth(&a));
    }
    // Fill-first would put all 40 on the first key; random does so with probability 2^-39.
    assert_eq!(keys.len(), 2, "random within the tier: {keys:?}");
    for n in 40..50 {
        let session = format!("s{n}");
        assert_done(&ask(&service, "slow", Some(&session), n));
    }
    assert_eq!(slow_accounts(&a, &b).len(), 1, "the ordinary route keeps fill-first");
}

#[test]
fn load_balancer_stays_sticky_when_affinity_is_off() {
    let (a, b, c) = three();
    let routing = "routing:\n  strategy: round-robin\n  session-affinity: false\n";
    let service = serve(&balanced(routing, &with_slow(&a, &b, &c)), 1000);
    assert_eq!(served_by(&service, &[&a, &b, &c], "fast", Some("s1"), 0), 0);
    let bound = last_auth(&a);
    for n in 1..20 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", Some("s1"), n), 0);
        assert_eq!(last_auth(&a), bound, "the load-balancer route stays sticky");
    }
    for n in 20..26 {
        assert_done(&ask(&service, "slow", Some("s1"), n));
    }
    assert!(
        slow_accounts(&a, &b).len() >= 2,
        "the ordinary route is not sticky with affinity off (round-robin moves on)"
    );
}

#[test]
fn load_balancer_recovery_does_not_take_back_a_session() {
    let (a, b, c) = three();
    let service = serve(&balanced("", &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    a.push(Reply::Json(429, SLOW_DOWN.into()));
    assert_done(&ask(&service, "fast", Some("s1"), 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "s1 binds to B while A cools");
    thread::sleep(COOL);
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", Some("s1"), 1),
        1,
        "s1 keeps B"
    );
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", Some("s2"), 2),
        0,
        "s2 starts on A"
    );
}

#[test]
fn load_balancer_overrides_global_order_only_for_its_route() {
    let (a, b, c) = three();
    let routing = "routing:\n  providers:\n    order: [up-b, up-a]\n";
    let entries = vec![
        entry(
            "up-a",
            &a,
            &[KEY_A],
            &[("model-a", Some("fast")), ("model-a-slow", Some("slow"))],
            &[],
        ),
        entry(
            "up-b",
            &b,
            &[KEY_B],
            &[("model-b", Some("fast")), ("model-b-slow", Some("slow"))],
            &[],
        ),
        up_c(&c),
    ];
    let service = serve(&balanced(routing, &entries), 1000);
    for n in 0..10 {
        assert_eq!(
            served_by(&service, &[&a, &b, &c], "fast", None, n),
            0,
            "the entry's tiers"
        );
    }
    for n in 10..20 {
        assert_eq!(
            served_by(&service, &[&a, &b, &c], "slow", None, n),
            1,
            "the global order"
        );
    }
}

#[test]
fn load_balancer_route_owns_its_bare_name() {
    let (a, b, c) = three();
    let (d, e) = (Mock::start(vec![]), Mock::start(vec![]));
    let entries = vec![
        up_a(&a),
        up_b(&b),
        up_c(&c),
        entry(
            "up-d",
            &d,
            &[KEY_D],
            &[("model-d", Some("fast"))],
            &[("prefix", "team-d")],
        ),
        entry("up-e", &e, &[KEY_E], &[("fast", None)], &[]),
    ];
    let service = serve(&balanced("", &entries), 1000);
    for n in 0..20 {
        assert_done(&ask(&service, "fast", None, n));
    }
    assert!(
        d.seen().is_empty() && e.seen().is_empty(),
        "unlisted entries no longer serve `fast`"
    );
    assert_eq!(
        served_by(&service, &[&a, &b, &c, &d, &e], "team-d/fast", None, 20),
        3,
        "the prefixed path still reaches D"
    );
}

#[test]
fn same_provider_in_two_targets_refuses_to_start() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let with_other = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast")), ("model-a2", Some("other"))],
        &[],
    );
    let lb = "load-balancers:\n  - name: fast\n    targets: [up-a/fast, up-a/other]\n";
    let service = Service::configured(true, &format!("{lb}{}", upstreams(&[with_other, up_b(&b)])));
    let (status, output) = service.refused_start();
    assert!(!status.success(), "{output}");
    assert!(output.contains("load-balancers[0]"), "{output}");
    assert!(output.contains("up-a"), "names the repeated provider: {output}");
}

#[test]
fn load_balancer_name_survives_force_model_prefix() {
    let (a, b, c) = three();
    let prefixed = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("prefix", "team-b")],
    );
    let routing = "routing:\n  force-model-prefix: true\n";
    let service = serve(&balanced(routing, &[up_a(&a), prefixed, up_c(&c)]), 1000);
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", None, 0),
        0,
        "`fast` is served"
    );
    a.push(Reply::Json(429, SLOW_DOWN.into()));
    assert_done(&ask(&service, "fast", None, 1));
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", None, 2),
        1,
        "A cools: up-b/fast"
    );
    assert!(sent_models(&b).iter().all(|m| m == "model-b"));
    assert_eq!(b.seen().len(), 2);
}

#[test]
fn excluded_provider_tier_is_empty() {
    let (a, b, c) = three();
    let routing = "routing:\n  providers:\n    exclude: [up-a]\n";
    let service = serve(&balanced(routing, &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    for n in 0..10 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", None, n), 1);
    }
    assert!(a.seen().is_empty());
}

#[test]
fn disabled_target_falls_through() {
    let (a, b, c) = three();
    let disabled = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast"))],
        &[("disabled", "true")],
    );
    let service = serve(&balanced("", &[disabled, up_b(&b), up_c(&c)]), 1000);
    for n in 0..5 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", None, n), 1);
    }
}

#[test]
fn invalid_load_balancers_refuse_to_start() {
    // slice-2-plan.md §4.2, startup checks 1-7: one case each, with the item and the field
    // the error must name.
    let cases: [(&str, &str, &str); 7] = [
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a/*]\n    weights: [1]\n",
            "load-balancers[0]",
            "weights",
        ),
        (
            "load-balancers:\n  - name: team/fast\n    targets: [up-a/*]\n",
            "load-balancers[0]",
            "name",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a/*]\n  - name: FAST\n    targets: [up-b/fast]\n",
            "load-balancers[1]",
            "name",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: []\n",
            "load-balancers[0]",
            "targets",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a]\n",
            "load-balancers[0]",
            "targets",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-x/fast]\n",
            "load-balancers[0]",
            "targets",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a/fast, up-a/fast]\n",
            "load-balancers[0]",
            "targets",
        ),
    ];
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    for (i, (lb, item, name)) in cases.into_iter().enumerate() {
        let service = Service::configured(true, &format!("{lb}{}", upstreams(&[up_a(&a), up_b(&b)])));
        let (status, output) = service.refused_start();
        assert!(!status.success(), "case {}: {output}", i + 1);
        assert!(
            output.contains(item) && output.contains(name),
            "case {}: names {item} and `{name}`: {output}",
            i + 1
        );
    }
}

#[path = "slice_route/anthropic.rs"]
mod anthropic;

#[path = "slice_route/catalog.rs"]
mod catalog;
#[path = "slice_route/catalog_codex.rs"]
mod catalog_codex;
#[path = "slice_route/count_rejection.rs"]
mod count_rejection;
#[path = "slice_route/deferred_chat.rs"]
mod deferred_chat;
#[path = "slice_route/gemini.rs"]
mod gemini;
#[path = "slice_route/listener_resp.rs"]
mod listener_resp;
#[path = "slice_route/management_http.rs"]
mod management_http;
#[path = "slice_route/responses.rs"]
mod responses;
#[path = "slice_route/stream_resume.rs"]
mod stream_resume;
#[path = "slice_route/upstream_websocket.rs"]
mod upstream_websocket;

#[path = "slice_route/speech.rs"]
mod speech;

#[path = "slice_route/images.rs"]
mod images;

#[path = "slice_route/videos.rs"]
mod videos;
