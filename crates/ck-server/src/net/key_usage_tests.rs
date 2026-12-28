//! `GET /v1/key/usage` through the served routes and the access log, which resolves addresses.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::HeaderMap;
use ck_config::Config;
use ck_provider::credential::AccountId;
use ck_provider::exec::{ExecError, FailureScope};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::*;

const PATH: &str = "/v1/key/usage";
const KEYS: &str = "access:
  api-keys:
    - fake-plain
    - {key: fake-limited, expires-at: '2999-01-01T00:00:00Z', limit: {tokens: 10, reset: month}}
    - {key: fake-off, disabled: true}
    - {key: fake-old, expires-at: '2020-01-01T00:00:00Z'}
";

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Value,
}

fn served(rt: &Arc<Runtime>) -> Router {
    crate::observability::api::router(rt, crate::routes::router(rt.clone()))
}

/// A GET of `uri` from the address `peer`.
async fn get_from(app: &Router, peer: &str, uri: &str, header: Option<(&str, &str)>) -> Answer {
    let peer = SocketAddr::new(peer.parse().unwrap(), 1);
    let mut request = Request::builder().uri(uri).extension(ConnectInfo(peer));
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let request = request.body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: serde_json::from_slice(&body).unwrap(),
    }
}

async fn ask(app: &Router, key: &str) -> Answer {
    let answer = get_from(app, "192.0.2.1", PATH, Some(("x-api-key", key))).await;
    assert_eq!(answer.headers[header::CACHE_CONTROL], "no-store");
    answer
}

#[tokio::test]
async fn each_state_is_answered_without_a_request_a_charge_or_a_record() {
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let rt = crate::testing::runtime(&format!(
        "{KEYS}observability: {{usage: {{usage-statistics-enabled: true}}}}\napi-keys:\n  openai-compatibility:\n    \
         - {{name: mock, base-url: 'http://{}/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model}}]}}\n",
        upstream.local_addr().unwrap()
    ))
    .await;
    rt.usage_queue().configure(true, &rt.config());
    let app = served(&rt);
    let quota = rt.control.quota();
    let admission = quota.admit("key-2").unwrap().unwrap();
    let charge = |tokens| {
        let mut scope = admission.scope();
        scope.observe(ck_quota::Usage {
            total: Some(tokens),
            ..Default::default()
        });
        quota.settle(scope);
    };
    let limited = |state: &str, used: u64| {
        let resets_at = quota.standing("key-2").unwrap().resets_at.map(time);
        json!({"state": state, "expires_at": "2999-01-01T00:00:00Z", "tokens":
            {"limit": 10, "used": used}, "cost_usd": null, "resets_at": resets_at})
    };
    charge(4);
    let ready = ask(&app, "fake-limited").await;
    assert_eq!((ready.status, ready.body), (200, limited("ready", 4)));
    charge(8);
    let reached = ask(&app, "fake-limited").await;
    assert_eq!((reached.status, reached.body), (200, limited("limit_reached", 12)));
    for (key, state, expires_at) in [
        ("fake-plain", "ready", None),
        ("fake-off", "disabled", None),
        ("fake-old", "expired", Some("2020-01-01T00:00:00Z")),
    ] {
        let answer = ask(&app, key).await;
        let expected =
            json!({"state": state, "tokens": null, "cost_usd": null, "resets_at": null, "expires_at": expires_at});
        assert_eq!((answer.status, answer.body), (200, expected), "{key}");
    }

    assert_eq!(quota.standing("key-2").unwrap().used, 12);
    assert!(rt.usage_queue().pop_oldest(10).is_empty());
    let unasked = upstream.accept().unwrap_err().kind();
    assert_eq!(unasked, std::io::ErrorKind::WouldBlock, "the upstream was asked");
}

#[tokio::test]
async fn cost_limits_report_exact_dollars_only() {
    let rt = crate::testing::runtime(&KEYS.replace("tokens: 10, reset: month", "usd: 0.000001, reset: never")).await;
    let quota = rt.control.quota();
    let mut scope = quota.admit("key-2").unwrap().unwrap().scope();
    scope.observe(ck_quota::Usage {
        total: Some(7),
        ..Default::default()
    });
    scope.cost_nano_usd = 1001;
    quota.settle(scope);
    let answer = ask(&served(&rt), "fake-limited").await;
    assert_eq!(
        answer.body,
        json!({"state":"limit_reached", "tokens":null, "resets_at":null,
        "expires_at":"2999-01-01T00:00:00Z", "cost_usd":{"used":"0.000001001","limit":"0.000001000"}})
    );
}

#[tokio::test]
async fn a_key_is_read_wherever_a_client_sends_it_and_opens_nothing_more() {
    let rt = crate::testing::runtime(KEYS).await;
    let app = served(&rt);
    for (uri, header) in [
        (PATH, Some(("authorization", "Bearer fake-off"))),
        (PATH, Some(("x-goog-api-key", "fake-off"))),
        (PATH, Some(("x-api-key", "fake-off"))),
        ("/v1/key/usage?key=fake-off", None),
        ("/v1/key/usage?auth_token=fake-off", None),
    ] {
        let answer = get_from(&app, "192.0.2.1", uri, header).await;
        assert_eq!(answer.status, 200, "{uri}");
        assert_eq!(answer.body["state"], "disabled", "{uri}");
    }
    for (key, message) in [
        ("fake-off", "API key is disabled"),
        ("fake-old", "API key has expired"),
        ("fake-other", "Invalid API key"),
    ] {
        let other = get_from(&app, "192.0.2.1", "/v1/models", Some(("x-api-key", key))).await;
        assert_eq!((other.status, &other.body["error"]["message"]), (401, &json!(message)));
    }
    for header in [None, Some(("x-api-key", "fake-other"))] {
        let here = get_from(&app, "192.0.2.1", PATH, header).await;
        let elsewhere = get_from(&app, "192.0.2.1", "/v1/models", header).await;
        assert_eq!((here.status, here.body), (401, elsewhere.body));
        assert_eq!(here.headers[header::CACHE_CONTROL], "no-store");
    }

    let open = crate::testing::runtime("").await;
    let answer = ask(&served(&open), "fake-plain").await;
    assert_eq!(answer.status, 404);
    assert_eq!(answer.body["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn ten_refused_lookups_hold_an_address_off() {
    let rt = crate::testing::runtime(KEYS).await;
    let app = served(&rt);
    let lookup = |peer: &'static str, key: &'static str| get_from(&app, peer, PATH, Some(("x-api-key", key)));
    for (peer, neighbour, other) in [
        ("192.0.2.1", "192.0.2.1", "192.0.2.2"),
        ("2001:db8::1", "2001:db8::ffff:0:0:2", "2001:db8:0:1::1"),
    ] {
        for _ in 0..10 {
            assert_eq!(lookup(peer, "fake-plain").await.status, 200);
            assert_eq!(lookup(peer, "fake-other").await.status, 401);
        }
        let held = lookup(neighbour, "fake-plain").await;
        assert_eq!(held.status, 429);
        assert_eq!(held.body["error"]["type"], "rate_limit_error");
        assert_eq!(held.headers[header::CACHE_CONTROL], "no-store");
        let seconds: u64 = held.headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
        assert!((1..=60).contains(&seconds), "{seconds}");
        assert_eq!(lookup(other, "fake-plain").await.status, 200);
    }
}

#[test]
fn refusals_end_with_their_minute_and_are_bounded() {
    let (refusals, start) = (Refusals::default(), Instant::now());
    let address = |n: u32| Some(IpAddr::from(n.to_be_bytes()));
    for _ in 0..MAX_REFUSED {
        assert_eq!(refusals.held(address(0), start), None);
        refusals.count(address(0), start);
    }
    assert_eq!(refusals.held(address(0), start + WINDOW / 4), Some(WINDOW * 3 / 4));
    assert_eq!(refusals.held(address(0), start + WINDOW), None);
    refusals.count(address(0), start + WINDOW);
    // A new minute counts anew.
    assert_eq!(refusals.held(address(0), start + WINDOW), None);

    let later = start + WINDOW + Duration::from_secs(1);
    for n in 1..=MAX_ADDRESSES as u32 {
        refusals.count(address(n), later);
    }
    assert_eq!(refusals.counted().len(), MAX_ADDRESSES);
    assert!(!refusals.counted().contains_key(&address(0)), "the oldest makes room");
}

/// A sign-in stored as `someone-<name>.json`.
fn login(rt: &Runtime, provider: &str, name: &str, disabled: bool) -> Credential {
    let meta = json!({"type": provider, "access_token": "fake-access", "disabled": disabled,
        "email": format!("someone-{name}@example.com")});
    load_login(rt, name, meta)
}

fn load_login(rt: &Runtime, name: &str, meta: Value) -> Credential {
    let dir = rt.config().auth_dir.clone();
    let path = dir.join(format!("someone-{name}.json"));
    ck_provider::credentials::from_document(&dir, &path, meta.as_object().unwrap().clone())
        .unwrap()
        .unwrap()
}

/// The Claude sign-in `a` with the given account and any other document fields.
fn claude_login(rt: &Runtime, email: &str, token: &str, fields: Value) -> Credential {
    let mut meta = json!({"type":"claude", "email":email, "access_token":token});
    meta.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    load_login(rt, "a", meta)
}

/// A Claude report: the used part and the seconds until the reset of either window.
fn claude_report(five_hours: (f64, i64), week: (f64, i64)) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (label, (used, reset)) in [("5h", five_hours), ("7d", week)] {
        for (part, value) in [
            ("utilization", used.to_string()),
            ("reset", (Utc::now().timestamp() + reset).to_string()),
        ] {
            let name = format!("anthropic-ratelimit-unified-{label}-{part}");
            let name = axum::http::HeaderName::try_from(name).unwrap();
            headers.insert(name, value.parse().unwrap());
        }
    }
    headers
}

fn publish(rt: &Runtime, text: &str) {
    let mut config = Config::parse(text).unwrap();
    config.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(config));
}

const ENTRY: &str = "api-keys: {claude: [{name: c, keys: [{api-key: sk-up}]}]}\n";

/// When the reports of [`with_accounts`] came: that of `a`, the older one of `b`, and those that
/// do not count, which are older still.
fn observed(now: SystemTime) -> [SystemTime; 3] {
    [30, 90, 300].map(|seconds| now - Duration::from_secs(seconds))
}

/// A runtime over `text`, and the id of its Claude API key. Of its sign-ins only `a`, `b` and the
/// Codex one, `d`, can serve and have a report that still holds.
async fn with_accounts(text: &str, now: SystemTime) -> (Arc<Runtime>, String) {
    let rt = crate::testing::runtime(text).await;
    let mut credentials: Vec<Credential> = rt.store().snapshot().iter().map(|c| (**c).clone()).collect();
    let api_key = credentials[0].id.clone();
    for (provider, name, disabled) in [
        ("claude", "a", false),
        ("claude", "b", false),
        ("claude", "past", false),
        ("claude", "silent", false),
        ("claude", "cooling", false),
        ("claude", "disabled", true),
        ("codex", "d", false),
        ("kimi", "e", false),
    ] {
        credentials.push(login(&rt, provider, name, disabled));
    }
    rt.store().reconcile(credentials);
    let account = |id: &str| AccountId::of(&rt.store().get(id).unwrap());
    let reports = rt.executors.claude.quota();
    let [newer, older, oldest] = observed(now);
    // A negative number is a reset that has passed.
    for (id, at, five_hours, week) in [
        ("someone-a.json", newer, (0.45, 7200), (0.10, 90_000)),
        ("someone-b.json", older, (0.30, 3600), (0.99, -5)),
        ("someone-past.json", oldest, (0.99, -5), (0.99, -5)),
        ("someone-cooling.json", oldest, (1.0, 60), (1.0, 60)),
        ("someone-disabled.json", oldest, (1.0, 60), (1.0, 60)),
        (api_key.as_str(), oldest, (1.0, 60), (1.0, 60)),
    ] {
        reports.observe_at(&account(id), "", &claude_report(five_hours, week), at);
    }
    let others: Vec<String> = (rt.store().snapshot().iter().map(|c| c.id.clone()))
        .filter(|id| id != "someone-cooling.json")
        .collect();
    let others: Vec<&str> = others.iter().map(String::as_str).collect();
    let mut error = ExecError::local(429, FailureScope::Credential, "quota");
    error.retry_after = Some(Duration::from_secs(600));
    crate::testing::select(&rt.control, rt.store(), "claude", "m", &others)
        .unwrap()
        .fail(error);
    let mut codex = HeaderMap::new();
    for (name, value) in [
        ("x-codex-primary-used-percent", "20"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-after-seconds", "600"),
    ] {
        codex.insert(name, value.parse().unwrap());
    }
    let codex_quota = rt.executors.codex.quota();
    codex_quota.observe(&account("someone-d.json"), "m", &codex);
    (rt, api_key)
}

#[tokio::test]
async fn the_accounts_of_a_provider_are_shown_together_once_the_setting_is_on() {
    let (off, on) = (
        format!("{KEYS}{ENTRY}"),
        format!("{KEYS}  show-account-quota: true\n{ENTRY}"),
    );
    let reported = SystemTime::now();
    let (rt, api_key) = with_accounts(&off, reported).await;
    let app = served(&rt);
    assert_eq!(ask(&app, "fake-plain").await.body.get("accounts"), None);
    publish(&rt, &on);
    let now = Utc::now();
    let body = ask(&app, "fake-plain").await.body;
    let text = body.to_string();
    for secret in ["fake", "key-1", "someone", "example.com", api_key.as_str()] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    let accounts = body["accounts"].as_array().unwrap();
    let shown: Vec<_> = accounts
        .iter()
        .map(|account| {
            let windows = account["windows"].as_array().unwrap().iter();
            let windows = windows.map(|w| (w["seconds"].as_u64().unwrap(), w["remaining_percent"].as_u64().unwrap()));
            (account["provider"].as_str().unwrap(), windows.collect::<Vec<_>>())
        })
        .collect();
    // 55 and 70 percent are left of the five hours; the week is known of one account only.
    assert_eq!(
        shown,
        [
            ("claude", vec![(18_000, 62), (604_800, 90)]),
            ("codex", vec![(18_000, 80)])
        ]
    );
    let seconds = |at: &Value| {
        let at = DateTime::parse_from_rfc3339(at.as_str().unwrap()).unwrap();
        (at.to_utc() - now).num_seconds()
    };
    let earliest = seconds(&accounts[0]["windows"][0]["resets_at"]);
    assert!((3500..=3600).contains(&earliest), "{earliest}");
    let [_, older, _] = observed(reported);
    assert_eq!(accounts[0]["observed_at"], time(older.into()));

    publish(&rt, &format!("routing: {{providers: {{exclude: [claude]}}}}\n{on}"));
    let left = ask(&app, "fake-plain").await.body;
    assert_eq!(left["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(left["accounts"][0]["provider"], "codex");
    publish(&rt, &off);
    assert_eq!(ask(&app, "fake-plain").await.body.get("accounts"), None);
}

#[tokio::test]
async fn quota_counts_only_accounts_serving_the_keys_models() {
    let config = format!(
        "access:
  show-account-quota: true
  api-keys:
    - fake-plain
    - {{key: fake-exact, models: [gpt-6-astra]}}
    - {{key: fake-pattern, models: ['GPT-6*']}}
    - {{key: fake-alias, models: [sonnet]}}
    - {{key: fake-prefixed, models: ['team/sonnet']}}
    - {{key: fake-upstream, models: [claude-sonnet-4-6]}}
    - {{key: fake-missing, models: [no-such-model]}}
{ENTRY}oauth: {{model-alias: {{claude: [{{name: claude-sonnet-4-6, alias: sonnet}}]}}}}
"
    );
    let (rt, _) = with_accounts(&config, SystemTime::now()).await;
    prefix_claude_account(&rt);
    let app = served(&rt);
    for (key, expected) in [
        ("fake-plain", &["claude", "codex"][..]),
        ("fake-exact", &["codex"]),
        ("fake-pattern", &["codex"]),
        ("fake-alias", &["claude"]),
        ("fake-prefixed", &["claude"]),
        ("fake-upstream", &[]),
        ("fake-missing", &[]),
    ] {
        assert_providers(&app, key, expected).await;
    }
    let prefixed = ask(&app, "fake-prefixed").await.body;
    assert_eq!(prefixed["accounts"][0]["windows"][0]["remaining_percent"], 55);
}

#[tokio::test]
async fn quota_counts_codex_accounts_ready_for_live_and_realtime() {
    let config = format!(
        "access:
  show-account-quota: true
  api-keys:
    - {{key: fake-realtime, models: [gpt-realtime]}}
    - {{key: fake-pattern, models: ['gpt-realtime*']}}
    - {{key: fake-live, models: [gpt-live-1-codex]}}
    - {{key: fake-usd, models: [gpt-realtime], limit: {{usd: 1, reset: never}}}}
    - {{key: fake-missing, models: [no-such-model]}}
{ENTRY}oauth: {{excluded-models: {{codex: ['*']}}}}
"
    );
    let (rt, _) = with_accounts(&config, SystemTime::now()).await;
    let app = served(&rt);
    let live_keys = ["fake-realtime", "fake-pattern", "fake-live"];
    for key in live_keys {
        assert_providers(&app, key, &["codex"]).await;
    }
    assert_providers(&app, "fake-missing", &[]).await;
    assert_providers(&app, "fake-usd", &[]).await;
    publish(
        &rt,
        &format!("model-prices: [{{match: gpt-live-1-codex, input: 0, output: 0}}]\n{config}"),
    );
    assert_providers(&app, "fake-usd", &["codex"]).await;

    publish(&rt, &format!("routing: {{providers: {{exclude: [codex]}}}}\n{config}"));
    for key in live_keys {
        assert_providers(&app, key, &[]).await;
    }
}

#[tokio::test]
async fn quota_counts_accounts_reachable_by_the_keys_router_names() {
    let config = format!(
        "access:
  show-account-quota: true
  api-keys:
    - {{key: fake-router, models: [pick-codex]}}
    - {{key: fake-implicit, models: [pick-any]}}
    - {{key: fake-excluded, models: [pick-neither]}}
{ENTRY}model-routers:
  - {{name: pick-codex, judge: claude-sonnet-4-6, models: ['gpt-6-astra(high)']}}
  - {{name: pick-any, judge: claude-sonnet-4-6}}
  - {{name: pick-neither, judge: claude-sonnet-4-6, models: ['team/claude-sonnet-4-6'], providers: {{exclude: [claude]}}}}
"
    );
    let (rt, _) = with_accounts(&config, SystemTime::now()).await;
    prefix_claude_account(&rt);
    let app = served(&rt);
    assert_providers(&app, "fake-router", &["codex"]).await;
    assert_providers(&app, "fake-implicit", &["claude", "codex"]).await;
    assert_providers(&app, "fake-excluded", &[]).await;
}

fn prefix_claude_account(rt: &Runtime) {
    let prefix = claude_login(rt, "someone-a@example.com", "fake-access", json!({"prefix": "team"}));
    let credentials = rt.store().snapshot();
    let credentials = credentials
        .iter()
        .map(|c| {
            if c.id == prefix.id {
                prefix.clone()
            } else {
                (**c).clone()
            }
        })
        .collect();
    rt.store().reconcile(credentials);
}

async fn assert_providers(app: &Router, key: &str, expected: &[&str]) {
    let answer = ask(app, key).await;
    assert_eq!(answer.status, 200, "{key}");
    let providers: Vec<_> = answer.body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["provider"].as_str().unwrap())
        .collect();
    assert_eq!(providers, expected, "{key}");
}

const SHOWN: &str = "access: {api-keys: [fake-plain], show-account-quota: true}\n";

/// Whether the answer to a key shows a quota, which can only be that of the sign-in `a`.
async fn quota_shown(app: &Router) -> bool {
    let body = ask(app, "fake-plain").await.body;
    !body["accounts"].as_array().unwrap().is_empty()
}

#[tokio::test]
async fn an_account_counts_while_the_selection_can_choose_it_for_one_of_its_models() {
    let rt = crate::testing::runtime(SHOWN).await;
    let app = served(&rt);
    let account = claude_login(&rt, "a@example.com", "fake-1", json!({}));
    let report = claude_report((0.5, 3600), (0.5, 3600));
    let reports = rt.executors.claude.quota();
    reports.observe_model(&AccountId::of(&account), "", &report);
    let weighted = "routing: {strategy: weighted-round-robin}\n";
    let excluded = "routing: {providers: {exclude: [claude]}}\n";
    for (expected, fields, settings) in [
        (true, json!({"weight": 0}), ""),
        (true, json!({"weight": 1}), weighted),
        (false, json!({"weight": 0}), weighted),
        (false, json!({}), "oauth: {excluded-models: {claude: ['*']}}\n"),
        (false, json!({}), excluded),
        (true, json!({"prefix": "team"}), excluded),
    ] {
        publish(&rt, &format!("{settings}{SHOWN}"));
        let case = format!("{fields} {settings}");
        let login = claude_login(&rt, "a@example.com", "fake-1", fields);
        rt.store().reconcile(vec![login]);
        assert_eq!(quota_shown(&app).await, expected, "{case}");
    }
}

#[tokio::test]
async fn a_report_is_not_shown_for_another_account_under_the_same_id() {
    let rt = crate::testing::runtime(SHOWN).await;
    let app = served(&rt);
    let report = claude_report((0.5, 3600), (0.5, 3600));
    let reports = rt.executors.claude.quota();
    let hold = |email: &str, token: &str| {
        let login = claude_login(&rt, email, token, json!({}));
        let account = AccountId::of(&login);
        rt.store().reconcile(vec![login]);
        account
    };
    let first = hold("a@example.com", "fake-1");
    reports.observe_model(&first, "m", &report);
    assert!(quota_shown(&app).await);
    hold("a@example.com", "fake-2");
    assert!(quota_shown(&app).await, "a renewed token keeps the report");
    let second = hold("b@example.com", "fake-3");
    assert!(!quota_shown(&app).await);
    assert!(reports.model_snapshots(&second).is_empty());
    // An answer that the first account still gets says nothing about the second.
    reports.observe_model(&first, "m", &report);
    assert!(!quota_shown(&app).await);
    reports.observe_model(&second, "m", &report);
    assert!(quota_shown(&app).await);
}
