//! Retry rounds, request-scoped rules and soonest-reset.

use std::net::TcpStream;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use super::*;

/// Two Claude API keys on `url`, `sk-fake-a` in the higher priority tier so it is tried
/// first; `extra` is added to its entry.
fn two_keys(url: &str, extra: &str) -> String {
    format!(
        "api-keys:\n  claude:\n    - name: a\n      base-url: {url}\n      priority: 10\n{extra}      models: [{{name: {MODEL}}}]\n      keys: [{{api-key: sk-fake-a}}]\n    - name: b\n      base-url: {url}\n      priority: 1\n      models: [{{name: {MODEL}}}]\n      keys: [{{api-key: sk-fake-b}}]\n"
    )
}

fn first_fails(hit: &Hit) -> Answer {
    match hit.key.as_str() {
        "sk-fake-a" => json_answer(503, r#"{"error":{"message":"first failed"}}"#),
        _ => json_answer(200, MESSAGE),
    }
}

/// Old `same_round_failover_preserves_lease_counts_and_last_error` (the last-error half).
#[test]
fn an_exhausted_round_returns_the_upstream_error_and_the_pools_wait() {
    let up = Upstream::start(|hit| {
        let words = match hit.key.as_str() {
            "sk-fake-a" => "first quota words",
            _ => "last quota words",
        };
        Answer::Full(
            429,
            vec![("content-type", "application/json".into()), ("retry-after", "1".into())],
            format!(r#"{{"type":"error","error":{{"type":"rate_limit_error","message":"{words}"}}}}"#),
        )
    });
    let service = start(&two_keys(&up.url, ""), &[]);
    let reply = message(&service, MODEL, "exhaust");
    assert_eq!(reply.status, 429, "{}", reply.body);
    // The upstreams say one second; an account rests for at least ten.
    let wait: u64 = http::header(&reply.head, "retry-after").unwrap().parse().unwrap();
    assert!(wait >= 10, "{wait}");
    assert!(reply.body.contains("last quota words"), "{}", reply.body);
    assert_eq!(up.keys(), ["sk-fake-a", "sk-fake-b"]);
}

/// Old `cap_is_per_round_and_skipped_credentials_age_by_round`.
#[test]
fn the_credential_cap_is_per_round_and_no_positive_wait_is_taken() {
    for (retry, status, sent) in [
        ("max-retry-credentials: 1", 503, vec!["sk-fake-a"]),
        (
            "max-retry-credentials: 1, request-retry: 1",
            200,
            vec!["sk-fake-a", "sk-fake-b"],
        ),
    ] {
        let up = Upstream::start(first_fails);
        let tail = format!("routing: {{retry: {{{retry}}}}}\n{}", two_keys(&up.url, ""));
        let service = start(&tail, &[]);
        let reply = message(&service, MODEL, "cap");
        assert_eq!(reply.status, status, "{retry}: {}", reply.body);
        assert_eq!(up.keys(), sent, "{retry}");
    }
    let up = Upstream::start(first_fails);
    let tail = format!(
        "routing: {{retry: {{request-retry: 3}}}}\napi-keys:\n  claude:\n    - name: a\n      base-url: {}\n      models: [{{name: {MODEL}}}]\n      keys: [{{api-key: sk-fake-a}}]\n",
        up.url
    );
    let service = start(&tail, &[]);
    assert_eq!(message(&service, MODEL, "alone").status, 503);
    assert_eq!(up.keys(), ["sk-fake-a"], "zero max wait prohibits a cooldown wait");
}

/// The per-credential half of `cap_is_per_round_and_skipped_credentials_age_by_round`: `b`
/// cannot join the second round although it was never tried.
#[test]
fn a_later_round_admits_only_credentials_with_retries_left() {
    let up = Upstream::start(first_fails);
    let entry = |name: &str, priority: u8, extra: &str| {
        format!(
            "    - name: {name}\n      base-url: {}\n      priority: {priority}\n{extra}      models: [{{name: {MODEL}}}]\n      keys: [{{api-key: sk-fake-{name}}}]\n",
            up.url
        )
    };
    let tail = format!(
        "routing: {{retry: {{max-retry-credentials: 1}}}}\napi-keys:\n  claude:\n{}{}{}",
        entry("a", 30, "      request-retry: 0\n      disable-cooling: true\n"),
        entry("b", 20, "      request-retry: 0\n"),
        entry("c", 10, "      request-retry: 1\n"),
    );
    let service = start(&tail, &[]);
    let reply = message(&service, MODEL, "rounds");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(up.keys(), ["sk-fake-a", "sk-fake-c"]);
}

/// Old `stop_continue_and_force_cooldown_are_independent`.
#[test]
fn request_scoped_rules_stop_or_continue_and_cool_independently() {
    for (action, status, first, second) in [
        ("stop", 400, vec!["sk-fake-a"], "sk-fake-a"),
        ("continue", 200, vec!["sk-fake-a", "sk-fake-b"], "sk-fake-a"),
        ("stop-and-cooldown", 400, vec!["sk-fake-a"], "sk-fake-b"),
        (
            "continue-and-cooldown",
            200,
            vec!["sk-fake-a", "sk-fake-b"],
            "sk-fake-b",
        ),
    ] {
        let up = Upstream::start(|hit| match hit.key.as_str() {
            "sk-fake-a" => json_answer(400, r#"{"error":{"message":"payload problem"}}"#),
            _ => json_answer(200, MESSAGE),
        });
        let rule = format!(
            "      disable-cooling: true\n      request-scoped-errors: [{{status: 400, match: [payload], action: {action}}}]\n"
        );
        let service = start(&two_keys(&up.url, &rule), &[]);
        let reply = message(&service, MODEL, "rule");
        assert_eq!(reply.status, status, "{action}: {}", reply.body);
        assert_eq!(up.keys(), first, "{action}");
        message(&service, MODEL, "next request");
        assert_eq!(up.keys()[first.len()], second, "{action}");
    }
}

const PARTIAL: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_partial\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
const STREAM: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"whole\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// Old `transport_and_precommit_faults_fail_over_without_poisoning`.
#[test]
fn transport_and_precommit_faults_fail_over_without_cooling() {
    for (name, stream) in [("transport", false), ("precommit", true)] {
        let up = Upstream::start(move |hit| match hit.key.as_str() {
            "sk-fake-a" if stream => Answer::Cut(PARTIAL),
            "sk-fake-a" => Answer::Drop,
            _ if stream => Answer::Full(200, vec![("content-type", "text/event-stream".into())], STREAM.into()),
            _ => json_answer(200, MESSAGE),
        });
        let service = start(&two_keys(&up.url, ""), &[]);
        for n in 0..2 {
            let reply = ask(&service, "/v1/messages", MODEL, stream, &format!("{name} {n}"));
            assert_eq!(reply.status, 200, "{name}: {}", reply.body);
            assert!(!reply.body.contains("msg_partial"), "{name}: {}", reply.body);
            if stream {
                assert!(reply.body.contains("whole"), "{name}: {}", reply.body);
                assert!(reply.body.contains("message_stop"), "{name}: {}", reply.body);
            }
        }
        assert_eq!(
            up.keys(),
            ["sk-fake-a", "sk-fake-b", "sk-fake-a", "sk-fake-b"],
            "{name}"
        );
    }
}

fn epoch(after: u64) -> String {
    let at = SystemTime::now() + Duration::from_secs(after);
    at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs().to_string()
}

/// Accounts whose weekly window resets in four days for the first one asked and in one day
/// for the other. `spent` uses up the five-hour window of the sooner one; `limited` answers
/// 429 for the later one.
fn resets(spent: &Arc<AtomicBool>, limited: &Arc<AtomicBool>) -> Upstream {
    let first = Mutex::new(String::new());
    let (spent, limited) = (spent.clone(), limited.clone());
    Upstream::start(move |hit| {
        let mut first = first.lock().unwrap();
        if first.is_empty() {
            first.clone_from(&hit.key);
        }
        let later = *first == hit.key;
        let weekly = epoch(if later { 4 * 86_400 } else { 86_400 });
        if later && limited.load(Ordering::SeqCst) {
            return Answer::Full(
                429,
                vec![
                    ("content-type", "application/json".into()),
                    ("anthropic-ratelimit-unified-7d-status", "rejected".into()),
                    ("anthropic-ratelimit-unified-7d-reset", weekly),
                    ("retry-after", "3600".into()),
                ],
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"quota"}}"#.into(),
            );
        }
        let five_hour = if !later && spent.load(Ordering::SeqCst) {
            "rejected"
        } else {
            "allowed"
        };
        Answer::Full(
            200,
            vec![
                ("content-type", "application/json".into()),
                ("anthropic-ratelimit-unified-7d-status", "allowed".into()),
                ("anthropic-ratelimit-unified-7d-reset", weekly),
                ("anthropic-ratelimit-unified-5h-status", five_hour.into()),
                ("anthropic-ratelimit-unified-5h-reset", epoch(3600)),
            ],
            MESSAGE.into(),
        )
    })
}

fn equal_keys(url: &str, strategy: &str) -> String {
    format!(
        "routing: {{strategy: {strategy}, session-affinity: false}}\napi-keys:\n  claude:\n    - name: a\n      base-url: {url}\n      models: [{{name: {MODEL}}}]\n      keys: [{{api-key: sk-fake-a}}]\n    - name: b\n      base-url: {url}\n      models: [{{name: {MODEL}}}]\n      keys: [{{api-key: sk-fake-b}}]\n"
    )
}

/// The accounts the next `n` requests reach, failovers included.
fn route(service: &Service, up: &Upstream, n: usize) -> Vec<String> {
    let before = up.keys().len();
    for i in 0..n {
        let reply = message(service, MODEL, &format!("reset {before} {i}"));
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    up.keys().split_off(before)
}

/// Old `soonest_weekly_reset_is_used_up_first_then_the_next`: each unknown account gets one
/// probe, then the one that resets sooner takes every request until it reports its five-hour
/// window used up. The account probed second is the one that reports the sooner reset. Once
/// the later account answers 429, the sooner one serves that request and the next ones.
#[test]
fn soonest_reset_follows_the_reset_the_upstream_reports() {
    let (spent, limited) = (Arc::default(), Arc::default());
    let up = resets(&spent, &limited);
    let service = start(&equal_keys(&up.url, "soonest-reset"), &[]);
    let keys = route(&service, &up, 5);
    assert_ne!(keys[0], keys[1], "one probe each: {keys:?}");
    assert_eq!(keys[2..], [keys[1].as_str(); 3], "the sooner reset is used up first");
    let (later, sooner) = (keys[0].as_str(), keys[1].as_str());
    spent.store(true, Ordering::SeqCst);
    assert_eq!(
        route(&service, &up, 3),
        [sooner, later, later],
        "a used-up window hands over"
    );
    limited.store(true, Ordering::SeqCst);
    assert_eq!(route(&service, &up, 1), [later, sooner], "a 429 fails over");
    assert_eq!(
        route(&service, &up, 2),
        [sooner, sooner],
        "the limited account stays out"
    );
}

/// Old `management_api_and_reload_switch_the_strategy`.
#[test]
fn a_patched_and_an_imported_strategy_apply_to_the_next_request() {
    let up = resets(&Arc::default(), &Arc::default());
    let service = start(&equal_keys(&up.url, "round-robin"), &[]);
    let keys = route(&service, &up, 4);
    let (later, sooner) = (keys[0].as_str(), keys[1].as_str());
    assert_ne!(later, sooner, "{keys:?}");
    assert_eq!(keys, [later, sooner, later, sooner], "round-robin spreads evenly");

    let body = r#"{"strategy":"soonest-reset"}"#;
    let mut read = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    read.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        read,
        "GET /admin/v0/config/resources/setting/routing HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {MANAGEMENT_KEY}\r\nConnection: close\r\n\r\n",
        service.port
    )
    .unwrap();
    let revision = http::header(&read_message(&mut read).expect("the resource").0, "etag").unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "PATCH /admin/v0/config/resources/setting/routing HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {MANAGEMENT_KEY}\r\nIf-Match: {revision}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        service.port,
        body.len()
    )
    .unwrap();
    let (head, body) = read_message(&mut stream).expect("a response");
    let patched = http::parse(head, body);
    assert_eq!(patched.status, 200, "{}", patched.body);
    assert_eq!(route(&service, &up, 3), [sooner; 3]);

    // The configuration file still says round-robin.
    let imported = Command::new(BIN)
        .args(["--management-base-url", &format!("http://127.0.0.1:{}", service.port)])
        .args(["--password", MANAGEMENT_KEY, "config", "import"])
        .arg(&service.config)
        .output()
        .unwrap();
    assert!(imported.status.success(), "{imported:?}");
    let mut spread = route(&service, &up, 2);
    spread.sort();
    assert_eq!(spread, ["sk-fake-a", "sk-fake-b"]);
}

/// With every account cooling down, the scheduler answers by itself: its own 429, which
/// says when to retry.
#[test]
fn exhausted_accounts_refuse_the_next_request_without_asking_the_upstream() {
    let up = Upstream::start(|_| {
        Answer::Full(
            429,
            vec![
                ("content-type", "application/json".into()),
                ("retry-after", "3600".into()),
            ],
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"quota"}}"#.into(),
        )
    });
    let service = start(&two_keys(&up.url, ""), &[]);
    let reply = message(&service, MODEL, "exhaust");
    assert_eq!(reply.status, 429, "{}", reply.body);
    assert_eq!(up.keys(), ["sk-fake-a", "sk-fake-b"]);
    let reply = message(&service, MODEL, "refused");
    assert_eq!(reply.status, 429, "{}", reply.body);
    let wait: u64 = http::header(&reply.head, "retry-after")
        .unwrap_or_else(|| panic!("no Retry-After: {}", reply.head))
        .parse()
        .unwrap();
    assert!((3500..=3600).contains(&wait), "{wait}");
    assert_eq!(up.keys().len(), 2, "nothing more is sent");
}
