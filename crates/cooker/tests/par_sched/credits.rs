//! The Antigravity credits fallback beyond one refused credential: order, scope and charge.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use super::*;

const CLAUDE: &str = "claude-sonnet-4-6";

/// An Antigravity upstream whose credits attempts are answered only when `accept` allows.
fn upstream(accept: impl Fn(&Hit) -> bool + Send + Sync + 'static) -> Upstream {
    Upstream::start(move |hit| {
        if hit.body.contains(CREDITS) && !accept(hit) {
            return json_answer(429, QUOTA);
        }
        antigravity(hit)
    })
}

const SWITCH: &str = "oauth: {providers: {antigravity: {antigravity-credits: true}}}\n";

const FRESH: &str = "2099-01-01T00:00:00Z";
const EXPIRED: &str = "2020-01-01T00:00:00Z";

/// A login on `up` with the token `ya29.<name>`, which nothing can refresh.
fn login(up: &Upstream, name: &str, prefix: &str, expired: &str) -> Value {
    json!({"type":"antigravity","access_token":format!("ya29.{name}"),"expired":expired,
        "project_id":"proj-credits","email":format!("{name}@example.invalid"),"prefix":prefix,"base_url":up.url})
}

/// Logins `a`, with the prefix `team`, and `b`.
fn two_logins(up: &Upstream, tail: &str) -> Service {
    start(
        &format!("{SWITCH}{tail}"),
        &[
            ("a.json", login(up, "a", "team", FRESH)),
            ("b.json", login(up, "b", "", FRESH)),
        ],
    )
}

/// An API key that serves the same model and is out of quota.
fn refused_key() -> (Upstream, String) {
    let up = Upstream::start(|_| {
        json_answer(
            429,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"m"}}"#,
        )
    });
    let entry = format!(
        "api-keys: {{claude: [{{name: key, base-url: '{}', keys: [{{api-key: sk-fake-a}}], models: [{{name: {CLAUDE}}}]}}]}}\n",
        up.url
    );
    (up, entry)
}

/// The tokens of the generate requests sent without and with credits, in arrival order.
fn sent(up: &Upstream) -> (Vec<String>, Vec<String>) {
    let (paid, plain): (Vec<Hit>, Vec<Hit>) = up
        .hits()
        .into_iter()
        .filter(|h| h.path.contains("enerateContent"))
        .partition(|h| h.body.contains(CREDITS));
    let keys = |hits: Vec<Hit>| hits.into_iter().map(|h| h.key).collect();
    (keys(plain), keys(paid))
}

#[test]
fn each_login_is_tried_once_with_credits_and_only_the_answer_is_debited() {
    let tried = AtomicUsize::new(0);
    let up = upstream(move |_| tried.fetch_add(1, Ordering::Relaxed) > 0);
    let service = two_logins(&up, "");
    let reply = message(&service, CLAUDE, "credits");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let (mut plain, mut paid) = sent(&up);
    plain.sort();
    paid.sort();
    assert_eq!(plain, ["ya29.a", "ya29.b"]);
    assert_eq!(paid, ["ya29.a", "ya29.b"]);
    service.wait_remaining(1_000_000 - 7);
}

#[test]
fn cooling_logins_reach_credits_without_another_plain_send() {
    let tried = AtomicUsize::new(0);
    let up = upstream(move |_| tried.fetch_add(1, Ordering::Relaxed) > 1);
    let service = two_logins(&up, "");
    let refused = message(&service, CLAUDE, "both refuse");
    assert_eq!(refused.status, 429, "{}", refused.body);
    let reply = message(&service, CLAUDE, "nothing selectable");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let (plain, paid) = sent(&up);
    assert_eq!((plain.len(), paid.len()), (2, 3), "{plain:?} {paid:?}");
    service.wait_remaining(1_000_000 - 7);
}

/// A warm-up asks for no answer, so nothing is paid for one while the logins cool down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_up_is_never_paid_with_credits() {
    use futures_util::StreamExt as _;
    let tried = AtomicUsize::new(0);
    let up = upstream(move |_| tried.fetch_add(1, Ordering::Relaxed) > 1);
    let service = two_logins(&up, "");
    assert_eq!(message(&service, CLAUDE, "both refuse").status, 429);
    let mut ws = wreq::Client::new()
        .websocket(format!("ws://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    let warm_up = json!({"type":"response.create","model":CLAUDE,"input":"hi","store":false,"generate":false});
    ws.send(wreq::ws::message::Message::text(warm_up.to_string()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), ws.next())
        .await
        .expect("an answer")
        .unwrap()
        .unwrap();
    let (plain, paid) = sent(&up);
    assert_eq!((plain.len(), paid.len()), (2, 2), "{plain:?} {paid:?}");
}

/// Login `a` is out of quota and `b` forbidden, so the second request finds both blocked.
#[test]
fn logins_blocked_for_different_reasons_reach_credits() {
    let up = Upstream::start(|hit| {
        if hit.key == "ya29.b" && hit.path.contains("enerateContent") {
            return json_answer(
                403,
                r#"{"error":{"code":403,"message":"m","status":"PERMISSION_DENIED"}}"#,
            );
        }
        antigravity(hit)
    });
    let service = two_logins(&up, "");
    message(&service, CLAUDE, "both refuse");
    assert_eq!(sent(&up).0.len(), 2);
    let reply = message(&service, CLAUDE, "nothing selectable");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let after = sent(&up);
    assert_eq!(after.0.len(), 2, "{after:?}");
}

/// An answer paid with credits leaves the model's quota cooldown: the next request goes straight
/// to credits.
#[test]
fn a_paid_answer_does_not_end_the_quota_cooldown() {
    let up = Upstream::start(antigravity);
    let service = start(SWITCH, &[("a.json", login(&up, "a", "", FRESH))]);
    for (text, paid) in [("first", 1), ("second", 2)] {
        let reply = message(&service, CLAUDE, text);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let (plain, credits) = sent(&up);
        assert_eq!((plain.len(), credits.len()), (1, paid), "{text}");
    }
}

/// A login named by its prefix, or left by `routing.providers`, is the only one paid with.
#[test]
fn credits_stay_on_the_logins_the_request_may_use() {
    for (tail, model, own, other) in [
        ("", "team/claude-sonnet-4-6", "ya29.a", "ya29.b"),
        (
            "routing: {providers: {exclude: [antigravity/a]}}\n",
            CLAUDE,
            "ya29.b",
            "ya29.a",
        ),
    ] {
        let up = upstream(move |hit| hit.key == other);
        let service = two_logins(&up, tail);
        let reply = message(&service, model, "scope");
        assert_eq!(reply.status, 429, "{model}: {}", reply.body);
        assert_eq!(sent(&up), (vec![own.into()], vec![own.into()]), "{model}");
    }
}

#[test]
fn only_antigravity_logins_are_tried_again() {
    let (key, entry) = refused_key();
    let up = upstream(|_| false);
    let service = two_logins(&up, &entry);
    let reply = message(&service, CLAUDE, "mixed");
    assert_eq!(reply.status, 429, "{}", reply.body);
    assert_eq!(key.keys(), ["sk-fake-a"]);
    assert_eq!(sent(&up).1.len(), 2);
}

#[test]
fn an_upstream_fault_other_than_quota_does_not_use_credits() {
    let up = Upstream::start(|hit| {
        if hit.path.contains("enerateContent") && !hit.body.contains(CREDITS) {
            return json_answer(500, r#"{"error":{"code":500,"message":"m","status":"INTERNAL"}}"#);
        }
        antigravity(hit)
    });
    let service = two_logins(&up, "");
    let reply = message(&service, CLAUDE, "fault");
    assert_eq!(reply.status, 500, "{}", reply.body);
    assert_eq!(sent(&up).1, Vec::<String>::new());
}

/// Login `c`, tried first, has an expired token it cannot refresh, so it is never sent with.
#[test]
fn a_login_that_cannot_be_prepared_is_not_paid_with() {
    let up = upstream(|hit| hit.key == "ya29.c");
    let service = start(
        &format!("{SWITCH}routing: {{providers: {{order: [antigravity/c]}}}}\n"),
        &[
            ("b.json", login(&up, "b", "", FRESH)),
            ("c.json", login(&up, "c", "", EXPIRED)),
        ],
    );
    let reply = message(&service, CLAUDE, "unprepared");
    assert_eq!(reply.status, 429, "{}", reply.body);
    assert_eq!(sent(&up), (vec!["ya29.b".into()], vec!["ya29.b".into()]));
}

/// The round ends on login `c`, which cannot be prepared, after the quota refusals.
#[test]
fn a_quota_refusal_reaches_credits_when_the_round_ends_on_another_fault() {
    let (_key, entry) = refused_key();
    let up = upstream(|_| true);
    let service = start(
        &format!("{SWITCH}{entry}routing: {{providers: {{order: [key, antigravity/b]}}}}\n"),
        &[
            ("b.json", login(&up, "b", "", FRESH)),
            ("c.json", login(&up, "c", "", EXPIRED)),
        ],
    );
    let reply = message(&service, CLAUDE, "last fault");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(sent(&up), (vec!["ya29.b".into()], vec!["ya29.b".into()]));
}

#[test]
fn the_routed_provider_is_the_login_that_paid() {
    let up = upstream(|hit| hit.key == "ya29.a");
    let service = two_logins(&up, "routing: {providers: {order: [antigravity/a]}}\n");
    let reply = message(&service, CLAUDE, "header");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(sent(&up).0, ["ya29.a", "ya29.b"]);
    assert_eq!(
        http::header(&reply.head, "x-ck-routed-provider").as_deref(),
        Some("antigravity/a"),
        "{}",
        reply.head
    );
}

#[test]
fn a_client_that_left_causes_no_credits_attempt() {
    let (seen, arrived) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let (seen, held) = (Mutex::new(seen), Mutex::new(held));
    let up = Upstream::start(move |hit| {
        if hit.path.contains("enerateContent") && !hit.body.contains(CREDITS) {
            seen.lock().unwrap().send(()).unwrap();
            let _ = held.lock().unwrap().recv_timeout(WAIT);
        }
        antigravity(hit)
    });
    let service = two_logins(&up, "routing: {retry: {max-retry-credentials: 1}}\n");
    let body = json!({"model":CLAUDE,"max_tokens":32,"messages":[{"role":"user","content":"leaving"}]}).to_string();
    let mut client = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    write!(
        client,
        "POST /v1/messages HTTP/1.1\r\nhost: x\r\nx-api-key: {CLIENT_KEY}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    arrived.recv_timeout(WAIT).unwrap();
    drop(client);
    thread::sleep(Duration::from_millis(500));
    release.send(()).unwrap();
    service.wait_lines("demo", 1);
    thread::sleep(Duration::from_millis(500));
    let (plain, paid) = sent(&up);
    assert_eq!((plain.len(), paid.len()), (1, 0), "{plain:?} {paid:?}");
    assert_eq!(service.remaining(), 1_000_000);
}

#[test]
fn a_private_judge_never_uses_credits() {
    let up = upstream(|_| false);
    let answer = Upstream::start(|_| json_answer(200, MESSAGE));
    let cache = std::env::temp_dir().join(format!("ck-credits-judge-{}.json", std::process::id()));
    std::fs::write(&cache, r#"{"fetchedAt":0,"data":[{"name":"top","evaluations":{"artificial_analysis_intelligence_index":70},"artificial_analysis_intelligence_index_cost":{"cost_per_task":{"total_cost":1}}}]}"#).unwrap();
    let service = two_logins(
        &up,
        &format!(
            "artificial-analysis: {{cache-file: '{}'}}\napi-keys:\n  claude:\n    - name: answer\n      base-url: {}\n      keys: [{{api-key: sk-fake-a}}]\n      models: [{{name: {MODEL}, alias: top}}]\nmodel-routers:\n  - {{name: smart, judge: {CLAUDE}, models: [top]}}\n",
            cache.display(),
            answer.url
        ),
    );
    std::fs::remove_file(&cache).unwrap();
    assert_eq!(message(&service, CLAUDE, "cool both").status, 429);
    let before = sent(&up);
    let reply = message(&service, "smart", "judge me");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(sent(&up), before);
}

/// The request log of a Chat request answered with credits holds the refused attempt and the
/// paid one.
#[test]
fn a_request_answered_with_credits_has_an_observation() {
    let up = upstream(|_| true);
    let service = start(
        &format!("{SWITCH}observability: {{logs: {{request-log: true}}}}\n"),
        &[("a.json", login(&up, "a", "", FRESH))],
    );
    let reply = ask(&service, "/v1/chat/completions", CLAUDE, false, "observed");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let log = loop {
        let log = service.log();
        let id = log
            .lines()
            .filter(|l| l.contains("POST") && l.contains("/v1/chat/completions"))
            .filter_map(|l| l.split("] [").nth(1))
            .find(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        if let Some(id) = id {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
            write!(
                stream,
                "GET /admin/v0/logs/requests/{id} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {MANAGEMENT_KEY}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let (head, body) = read_message(&mut stream).unwrap();
            let reply = http::parse(head, body);
            if reply.status != 404 {
                break reply;
            }
        }
        assert!(std::time::Instant::now() < deadline, "no request log");
        std::thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(log.status, 200, "{}", log.body);
    let attempts = log.body.matches(r#""kind":"gateway_attempt""#).count();
    assert_eq!(attempts, 2, "{}", log.body);
}
