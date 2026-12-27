//! End-to-end tests of routing: one public route name served by several OpenAI-compatible
//! targets, account prefixes, the default and the explicit distribution, session stickiness,
//! failover before commitment with one charge per attempt, and the per-route `load-balancers`
//! list.
//!
//! Like `slice_chat.rs`, every test drives a spawned `cooker` child process over HTTP and
//! observes only HTTP, the request log and the published database. The helpers are
//! `slice_chat.rs`'s, shared by module path. Each mock target is its own [`Mock`] on its own port.
//!
//! Observable surface these tests fix beyond `slice_chat.rs`:
//! - One request-log line per attempt, `key=value` fields as in `slice_chat.rs` plus `attempt=<n>`
//!   (1-based, the same `request_id` for every attempt of one request) and the selection
//!   result as one of the values `sticky`, `fresh` or `rebind`; `target=<entry>/<model>`
//!   names the entry and the upstream model the attempt was sent with.
//! - `X-Ck-Routed-Provider: <entry name>` when `routing.providers` sets `order` or `exclude`,
//!   and on `load-balancers` routes.
//! - Timing: a 429 without a stated reset cools an account for 1 s (`quota_backoff`), a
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
const OTHER_KEY: &str = "other-key";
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

/// A service with the access section, a limit of `tokens` on [`CLIENT_KEY`] and `tail`.
fn serve(tail: &str, tokens: u64) -> Service {
    let mut service = Service::configured(true, tail);
    service.limit(CLIENT_KEY, tokens);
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

/// The attempt lines of `demo`, waiting until there are at least `count`. Only they name a route:
/// a refused or a locally answered request, such as an admission probe, has a line of its own.
fn attempts(service: &Service, count: usize) -> Vec<String> {
    service.wait_lines("demo route=", count)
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
// The main cases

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
    // B instead of trying A again.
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
fn unknown_model_is_refused_without_an_upstream_call() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two("", &a, &b), 1000);
    let reply = ask(&service, "nope", None, 0);
    assert_error(&reply, 404, "model_not_found");
    assert_eq!(reply.json()["error"]["message"], "unknown provider for model nope");
    assert!(a.seen().is_empty() && b.seen().is_empty());
}

/// `check_route_only`: an image-only and a speech-only model are refused on the Chat route
/// with 400, which no retry can change, before any upstream call.
#[test]
fn image_and_speech_only_models_are_refused_on_the_chat_route() {
    let a = Mock::start(vec![]);
    let models = [("model-a", Some("gpt-image-2")), ("model-a", Some("grok-tts"))];
    let service = serve(&upstreams(&[entry("up-a", &a, &[KEY_A], &models, &[])]), 1000);
    let image = ask(&service, "gpt-image-2", None, 0);
    assert_eq!(image.status, 400, "{}", image.body);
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
    // docs/examples/slice-1.yaml as written; only the two host-specific values (listen
    // port, mock address) are replaced so the test runs beside others.
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/slice-1.yaml")).unwrap();
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = Service::with_config(|port| {
        let mut out = text.clone();
        for (from, to) in [
            ("port: 9100", format!("port: {port}")),
            ("http://127.0.0.1:18081/v1", mock.base_url()),
        ] {
            assert_eq!(out.matches(from).count(), 1, "{from}");
            out = out.replace(from, &to);
        }
        out
    });
    service.start();
    assert_done(&service.post(CLIENT_KEY, &http::chat_with_usage()));
    assert_eq!(upstream_body(&mock.seen()[0])["model"], "up-model");
    service.wait_remaining(1_000_000 - 7);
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
// The unset defaults. Requests without a session header each carry their own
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

#[path = "slice_route/anthropic.rs"]
mod anthropic;

#[path = "slice_route/antigravity_search.rs"]
mod antigravity_search;

#[path = "slice_route/catalog.rs"]
mod catalog;
#[path = "slice_route/catalog_codex.rs"]
mod catalog_codex;
#[path = "slice_route/codex_alpha.rs"]
mod codex_alpha;
#[path = "slice_route/codex_errors.rs"]
mod codex_errors;
#[path = "slice_route/codex_replay.rs"]
mod codex_replay;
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
#[path = "slice_route/model_limits.rs"]
mod model_limits;
#[path = "slice_route/responses.rs"]
mod responses;
#[path = "slice_route/stream_resume.rs"]
mod stream_resume;
#[path = "slice_route/upstream_websocket.rs"]
mod upstream_websocket;
#[path = "slice_route/websocket_control.rs"]
mod websocket_control;
#[path = "slice_route/websocket_disconnect.rs"]
mod websocket_disconnect;

#[path = "slice_route/speech.rs"]
mod speech;

#[path = "slice_route/image_items.rs"]
mod image_items;
#[path = "slice_route/image_tool.rs"]
mod image_tool;
#[path = "slice_route/images.rs"]
mod images;

#[path = "slice_route/videos.rs"]
mod videos;

#[path = "slice_route/failover.rs"]
mod failover;
#[path = "slice_route/load_balancers.rs"]
mod load_balancers;
#[path = "slice_route/par_http2.rs"]
mod par_http2;
#[path = "slice_route/par_http2_failover.rs"]
mod par_http2_failover;
#[path = "slice_route/par_http2_limits.rs"]
mod par_http2_limits;
#[path = "slice_route/par_http2_models.rs"]
mod par_http2_models;
#[path = "slice_route/par_http2_relay.rs"]
mod par_http2_relay;
#[path = "slice_route/par_http2_surface.rs"]
mod par_http2_surface;
#[path = "slice_route/public_names.rs"]
mod public_names;
#[path = "slice_route/session_binding.rs"]
mod session_binding;
