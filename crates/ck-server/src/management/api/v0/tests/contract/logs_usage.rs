//! The cases of the logs and usage operations, and what they do to what is stored.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::*;
use crate::observability::capture::dispatcher::Dispatcher;
use crate::observability::usage_costs::Counts;

mod model_prices;
use model_prices::model_prices;

const LOGS: &str = "/admin/v0/logs";
const ERRORS: &str = "/admin/v0/logs/errors";
const KEYS: &str = "/admin/v0/usage/upstream-keys";
const CLIENT_KEYS: &str = "/admin/v0/usage/client-keys";
const COSTS: &str = "/admin/v0/usage/costs?group=model";
const DRAIN: &str = "/admin/v0/usage/queue/drain";
/// The key of `acme` in [`CONFIG`], by its `auth_index`.
const RESET: &str = "/admin/v0/usage/upstream-keys/acme/afaf0abdc85ec85c/cooldown/reset";
const NO_KEY: &str = "/admin/v0/usage/upstream-keys/acme/0000000000000000/cooldown/reset";
/// The newest of the three error logs.
const ERROR_LOG: &str = "error-v1-chat-2026-01-03T000000-cccc3333.log";
const ERROR_LOG_PATH: &str = "/admin/v0/logs/errors/error-v1-chat-2026-01-03T000000-cccc3333.log";
const LINE: &str = "[2026-01-02 03:04:05] [--------] [info ] [main.go:1] started";
const CONFIG: &str = "config-version: 8
observability: {logs: {logging-to-file: true}, usage: {usage-statistics-enabled: true}}
api-keys:
  claude:
    - keys: [{api-key: fake-usage-key}]
  openai-compatibility:
    - name: acme
      base-url: http://127.0.0.1:9/v1
      keys: [{api-key: fake-other-key}]
      models: [{name: up}]
";

/// What stands where the server looks for its logs.
#[derive(Clone, Copy)]
enum Logs {
    /// `main.log`, three error logs and an empty history of requests.
    Kept,
    /// Nothing.
    Absent,
    /// A file instead of the directory, and no history of requests.
    Unreadable,
    /// The log files of `Kept`, and no observation directory.
    Unkept,
}

fn write_at(path: &Path, text: &str, modified: SystemTime) {
    std::fs::write(path, text).unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
}

fn server(config: &str, logs: Logs) -> (Served, PathBuf) {
    let root = std::env::temp_dir().join(format!("cooker-v0-logs-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let dir = root.join("logs");
    match logs {
        Logs::Kept | Logs::Unkept => {
            std::fs::create_dir(&dir).unwrap();
            // Fixed times, so that markers and listings are the same on every run.
            let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            write_at(&dir.join("main.log"), &format!("{LINE}\n"), start);
            for (at, id) in ["aaaa1111", "bbbb2222", "cccc3333"].into_iter().enumerate() {
                let path = dir.join(format!("error-v1-chat-2026-01-0{}T000000-{id}.log", at + 1));
                write_at(&path, id, start + Duration::from_secs(at as u64));
            }
        }
        Logs::Absent => {}
        Logs::Unreadable => std::fs::write(&dir, "not a directory").unwrap(),
    }
    let options = Options {
        management_password: Some(KEY.to_owned()),
        log_dir: Some(dir.clone()),
        log_zone: chrono::FixedOffset::east_opt(0),
        ..Options::default()
    };
    let server = served_with(config, options, |rt| {
        if matches!(logs, Logs::Kept) {
            let mut private = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
            private.create(root.join("observations")).unwrap();
        }
        if matches!(logs, Logs::Kept | Logs::Unkept) {
            let history = Dispatcher::fixture(&root, &rt.config());
            assert!(rt.observation.set(history).is_ok());
        }
    });
    (server, dir)
}

/// Client keys in each state; `key-1` used seven tokens today and `key-2` exceeded its USD limit.
const LIMITED: &str = "access:
  api-keys:
    - {key: fake-a, limit: {tokens: 8, reset: day}}
    - {key: fake-b, limit: {usd: 0.07, reset: never}}
    - {key: fake-c, expires-at: '2026-01-02T03:04:05Z'}
    - {key: fake-d, disabled: true, expires-at: '2026-01-02T03:04:05Z'}
    - fake-e
";

fn client_keys() -> BoxFuture<'static, Served> {
    let charge = |rt: &crate::Runtime| {
        let quota = rt.control.quota();
        for id in ["key-1", "key-2"] {
            let mut scope = quota.admit(id).unwrap().unwrap().scope();
            scope.observe(ck_quota::Usage {
                total: None,
                input: Some(4),
                output: Some(3),
            });
            scope.cost_nano_usd = 70_000_001;
            quota.settle(scope);
        }
    };
    let options = Options {
        management_password: Some(KEY.to_owned()),
        ..Options::default()
    };
    async move { served_with(LIMITED, options, charge) }.boxed()
}

/// The days of [`costs`], recent ones as older than ninety days are not shown.
fn cost_days() -> [chrono::NaiveDate; 2] {
    let today = chrono::Local::now().date_naive();
    [2, 1].map(|days| today - chrono::Days::new(days))
}

/// Two days of counts: 3 requests of 2 client keys, and one without a key whose model has no price.
fn costs() -> BoxFuture<'static, Served> {
    let count = |rt: &crate::Runtime| {
        let [first, second] = cost_days();
        for (day, model, key, provider, cost_nano_usd) in [
            (first, "claude-sonnet", "key-1", "claude", 1_500_000_000),
            (first, "gpt", "key-2", "codex", 20),
            (second, "gpt", "key-1", "codex", 3),
            (second, "local", "", "acme", 0),
        ] {
            let counts = Counts {
                requests: 1,
                input_tokens: 100,
                cached_input_tokens: 40,
                cache_write_tokens: 10,
                output_tokens: 7,
                cost_nano_usd,
                unpriced_tokens: if cost_nano_usd == 0 { 107 } else { 0 },
            };
            rt.costs.count(day, model, key, provider, &counts);
        }
    };
    let options = Options {
        management_password: Some(KEY.to_owned()),
        ..Options::default()
    };
    async move { served_with("config-version: 8\n", options, count) }.boxed()
}

pub(super) fn kept() -> BoxFuture<'static, Served> {
    async { server(CONFIG, Logs::Kept).0 }.boxed()
}

/// One upstream key, to keep its example short.
fn one_key() -> BoxFuture<'static, Served> {
    async {
        let config = "config-version: 8\napi-keys: {claude: [{keys: [{api-key: fake-usage-key}]}]}\n";
        server(config, Logs::Absent).0
    }
    .boxed()
}

fn off() -> BoxFuture<'static, Served> {
    async { server("config-version: 8\n", Logs::Kept).0 }.boxed()
}

fn absent() -> BoxFuture<'static, Served> {
    async { server(CONFIG, Logs::Absent).0 }.boxed()
}

fn unreadable() -> BoxFuture<'static, Served> {
    async { server(CONFIG, Logs::Unreadable).0 }.boxed()
}

/// A server with two records in its usage queue, the second not JSON.
fn queued() -> BoxFuture<'static, Served> {
    async { queued_with(Logs::Absent) }.boxed()
}

fn queued_with(logs: Logs) -> Served {
    let server = server(CONFIG, logs).0;
    let queue = server.state.rt.usage_queue();
    queue.enqueue(br#"{"model":"first"}"#.to_vec());
    queue.enqueue(b"second".to_vec());
    server
}

const fn case(
    operation: &'static str,
    status: u16,
    path: &'static str,
    setup: fn() -> BoxFuture<'static, Served>,
) -> Case {
    Case {
        operation,
        status,
        path,
        body: "",
        setup,
    }
}

pub(super) const LOGS_USAGE: &[Case] = &[
    case("getLogs", 200, "/admin/v0/logs?limit=1", kept),
    case("getLogs", 400, "/admin/v0/logs?page=1", kept),
    case("getLogs", 500, LOGS, unreadable),
    case("clearLogs", 200, LOGS, kept),
    case("clearLogs", 400, LOGS, off),
    case("clearLogs", 404, LOGS, absent),
    case("clearLogs", 500, LOGS, unreadable),
    case("listErrorLogs", 200, "/admin/v0/logs/errors?limit=2", kept),
    case("listErrorLogs", 400, "/admin/v0/logs/errors?newest=1", kept),
    case("listErrorLogs", 500, ERRORS, unreadable),
    case("downloadErrorLog", 200, ERROR_LOG_PATH, kept),
    case("downloadErrorLog", 400, "/admin/v0/logs/errors/..%2Fmain.log", kept),
    case("downloadErrorLog", 404, "/admin/v0/logs/errors/main.log", kept),
    case("downloadErrorLog", 500, ERROR_LOG_PATH, unreadable),
    case("downloadRequestLog", 200, "/admin/v0/logs/requests/cccc3333", kept),
    case("downloadRequestLog", 400, "/admin/v0/logs/requests/a%5Cb", kept),
    case("downloadRequestLog", 404, "/admin/v0/logs/requests/zzzz9999", kept),
    case(
        "downloadRequestLog",
        500,
        "/admin/v0/logs/requests/zzzz9999",
        unreadable,
    ),
    case("getClientKeyUsage", 200, CLIENT_KEYS, client_keys),
    case(
        "getClientKeyUsage",
        400,
        "/admin/v0/usage/client-keys?state=ready",
        client_keys,
    ),
    case("listModelPrices", 200, "/admin/v0/model-prices?limit=1", model_prices),
    case("listModelPrices", 400, "/admin/v0/model-prices?limit=0", model_prices),
    case("getUsageCosts", 200, COSTS, costs),
    case("getUsageCosts", 400, "/admin/v0/usage/costs?group=week", costs),
    case("getUpstreamKeyUsage", 200, KEYS, one_key),
    case(
        "getUpstreamKeyUsage",
        400,
        "/admin/v0/usage/upstream-keys?provider=acme",
        kept,
    ),
    case("resetUpstreamKeyCooldown", 200, RESET, kept),
    case("resetUpstreamKeyCooldown", 404, NO_KEY, kept),
    case("drainUsageQueue", 200, DRAIN, queued),
    case("drainUsageQueue", 400, "/admin/v0/usage/queue/drain?count=0", queued),
];

/// The JSON of one request with the key.
async fn json_of(server: &Served, method: Method, path: &str, status: u16) -> Value {
    let (got, _, body) = server.call(method, path, Some(KEY)).await;
    assert_eq!(got.as_u16(), status, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn the_queue_is_drained_only_by_post() {
    let server = queued_with(Logs::Absent);
    let (status, _, body) = server.call(Method::GET, DRAIN, Some(KEY)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let first = json_of(&server, Method::POST, DRAIN, 200).await;
    assert_eq!(
        first,
        json!({"records": [{"model": "first"}]}),
        "nothing was taken before"
    );
    let rest = json_of(&server, Method::POST, &format!("{DRAIN}?count=5"), 200).await;
    assert_eq!(rest, json!({"records": ["second"]}));
    let none = json_of(&server, Method::POST, DRAIN, 200).await;
    assert_eq!(none, json!({"records": []}), "what was answered is gone");
}

fn names(page: &Value, member: &str, field: &str) -> Vec<String> {
    items(&page[member])
        .map(|(_, entry)| entry[field].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn listings_are_read_in_pages_by_their_next_links() {
    let server = kept().await;
    let first = json_of(&server, Method::GET, &format!("{ERRORS}?limit=2"), 200).await;
    assert_eq!(names(&first, "files", "name")[0], ERROR_LOG);
    let next = first["links"][0]["href"].as_str().unwrap();
    assert!(next.starts_with("errors?limit=2&marker="), "{next}");
    let last = json_of(&server, Method::GET, &format!("{LOGS}/{next}"), 200).await;
    assert_eq!(
        names(&last, "files", "name"),
        ["error-v1-chat-2026-01-01T000000-aaaa1111.log"]
    );
    assert_eq!(last["links"], json!([]));
    for query in ["marker=none", "limit=0", "limit=x"] {
        let refused = json_of(&server, Method::GET, &format!("{ERRORS}?{query}"), 400).await;
        assert_eq!(refused["errors"][0]["code"], "invalid_query", "{query}");
    }

    let first = json_of(&server, Method::GET, &format!("{KEYS}?limit=1"), 200).await;
    assert_eq!(names(&first, "upstream_keys", "provider"), ["acme"]);
    let next = first["links"][0]["href"].as_str().unwrap();
    let base = KEYS.strip_suffix("upstream-keys").unwrap();
    let last = json_of(&server, Method::GET, &format!("{base}{next}"), 200).await;
    assert_eq!(names(&last, "upstream_keys", "provider"), ["claude"]);
    assert_eq!(last["links"], json!([]));
    assert!(!last.to_string().contains("fake-"), "{last}");
}

#[tokio::test]
async fn each_client_key_shows_its_count_and_state() {
    let server = client_keys().await;
    let daily = server.state.rt.control.quota().standing("key-1").unwrap();
    let midnight = daily.resets_at.expect("a daily count starts anew");
    let midnight = midnight.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let all = json_of(&server, Method::GET, CLIENT_KEYS, 200).await;
    let entry = |id, tokens, cost, resets_at, state| json!({"id": id, "tokens": tokens, "cost_usd": cost, "resets_at": resets_at, "state": state});
    assert_eq!(
        all["client_keys"],
        json!([
            entry(
                "key-1",
                json!({"used":7,"limit":8}),
                json!(null),
                json!(midnight),
                "ready"
            ),
            entry(
                "key-2",
                json!(null),
                json!({"used":"0.070000001","limit":"0.070000000"}),
                json!(null),
                "limit_reached"
            ),
            entry("key-3", json!(null), json!(null), json!(null), "expired"),
            entry("key-4", json!(null), json!(null), json!(null), "disabled"),
            entry("key-5", json!(null), json!(null), json!(null), "ready"),
        ])
    );
    let first = json_of(&server, Method::GET, &format!("{CLIENT_KEYS}?limit=4"), 200).await;
    let next = first["links"][0]["href"].as_str().unwrap();
    let last = json_of(&server, Method::GET, &format!("/admin/v0/usage/{next}"), 200).await;
    assert_eq!(names(&last, "client_keys", "id"), ["key-5"]);
    assert_eq!(last["links"], json!([]));
}

#[tokio::test]
async fn costs_are_added_up_by_the_group_asked_for() {
    let server = costs().await;
    let [first, second] = cost_days().map(|day| day.to_string());
    for (group, values) in [
        ("day", json!([[first, 2, "1.500000020"], [second, 2, "0.000000003"]])),
        (
            "client_key",
            json!([
                ["", 1, "0.000000000"],
                ["key-1", 2, "1.500000003"],
                ["key-2", 1, "0.000000020"]
            ]),
        ),
        (
            "provider",
            json!([
                ["acme", 1, "0.000000000"],
                ["claude", 1, "1.500000000"],
                ["codex", 2, "0.000000023"]
            ]),
        ),
        (
            "model",
            json!([
                ["claude-sonnet", 1, "1.500000000"],
                ["gpt", 2, "0.000000023"],
                ["local", 1, "0.000000000"]
            ]),
        ),
    ] {
        let answer = json_of(
            &server,
            Method::GET,
            &format!("/admin/v0/usage/costs?group={group}"),
            200,
        )
        .await;
        let rows: Vec<_> = items(&answer["rows"])
            .map(|(_, row)| json!([row["value"], row["requests"], row["cost_usd"]]))
            .collect();
        assert_eq!(json!(rows), values, "{group}");
        assert_eq!(answer["group"], group);
        assert_eq!(answer["requests"], 4, "{group}");
        assert_eq!(answer["input_tokens"], 400, "{group}");
        assert_eq!(answer["cost_usd"], "1.500000023", "{group}");
        assert_eq!(answer["unpriced_tokens"], 107, "{group}");
    }
    let empty = json_of(&server, Method::GET, "/admin/v0/usage/costs?to=2025-12-31", 200).await;
    assert_eq!((&empty["from"], &empty["rows"]), (&json!("2025-12-02"), &json!([])));
    for query in ["from=2026-01-02&to=2026-01-01", "from=1&to=2026-01-01", "limit=1"] {
        let path = format!("/admin/v0/usage/costs?{query}");
        let refused = json_of(&server, Method::GET, &path, 400).await;
        assert_eq!(refused["errors"][0]["code"], "invalid_query", "{query}");
    }
}

#[tokio::test]
async fn the_log_is_followed_by_its_next_link_and_cleared() {
    let (server, dir) = server(CONFIG, Logs::Kept);
    let first = json_of(&server, Method::GET, LOGS, 200).await;
    assert_eq!(first["lines"], json!([LINE]));
    let next = first["links"][0]["href"].as_str().unwrap().to_owned();
    let added = "[2026-01-02 03:04:06] [--------] [info ] [main.go:2] added";
    std::fs::write(dir.join("main.log"), format!("{LINE}\n{added}\n")).unwrap();
    let follow = format!("/admin/v0/{next}");
    let second = json_of(&server, Method::GET, &follow, 200).await;
    assert_eq!(second["lines"], json!([added]));

    let cleared = json_of(&server, Method::DELETE, LOGS, 200).await;
    assert_eq!(cleared["removed"], 0);
    assert_eq!(std::fs::read_to_string(dir.join("main.log")).unwrap(), "");
}

#[tokio::test]
async fn an_unknown_parameter_of_the_drain_takes_nothing() {
    let server = queued().await;
    let unknown = json_of(&server, Method::POST, &format!("{DRAIN}?counts=0"), 400).await;
    assert_eq!(unknown["errors"][0]["code"], "invalid_query");
    let all = json_of(&server, Method::POST, &format!("{DRAIN}?count=5"), 200).await;
    assert_eq!(all, json!({"records": [{"model": "first"}, "second"]}));
}

#[tokio::test]
async fn an_undecodable_path_is_refused_in_json() {
    let server = kept().await;
    for path in [ERRORS, "/admin/v0/logs/requests"] {
        let refused = json_of(&server, Method::GET, &format!("{path}/%FF"), 400).await;
        assert_eq!(refused["errors"][0]["code"], "invalid_path", "{path}");
    }
}

#[tokio::test]
async fn a_bad_limit_is_refused_without_a_log_directory() {
    let server = absent().await;
    let refused = json_of(&server, Method::GET, &format!("{LOGS}?limit=0"), 400).await;
    assert_eq!(refused["errors"][0]["code"], "invalid_query");
}

#[tokio::test]
async fn error_logs_are_listed_while_request_logging_is_on() {
    let config = "config-version: 8\nobservability: {logs: {request-log: true}}\n";
    let server = server(config, Logs::Kept).0;
    let listed = json_of(&server, Method::GET, ERRORS, 200).await;
    assert_eq!(listed["files"].as_array().map(Vec::len), Some(3), "{listed}");
    assert_eq!(listed["files"][0]["name"], ERROR_LOG);
}

#[tokio::test]
async fn a_record_is_not_found_on_a_server_that_keeps_none() {
    let server = server(CONFIG, Logs::Unkept).0;
    let refused = json_of(&server, Method::GET, "/admin/v0/logs/requests/zzzz9999", 404).await;
    let error = &refused["errors"][0];
    assert_eq!(error["code"], "records_not_kept", "{refused}");
    let detail = error["detail"].as_str().unwrap();
    assert!(detail.contains("only kept when the observation directory"), "{detail}");
    let (status, _, body) = server
        .call(Method::GET, "/admin/v0/logs/requests/cccc3333", Some(KEY))
        .await;
    assert_eq!(status.as_u16(), 200, "a log file is still served: {body}");
}

/// A log file on disk is served when the observation store is unavailable;
/// without one the answer stays an error, never "not found".
#[tokio::test]
async fn a_log_file_is_served_when_the_observation_store_fails() {
    let (server, dir) = server(CONFIG, Logs::Kept);
    server.state.rt.observation.get().unwrap().stop();
    let path = "/admin/v0/logs/requests/req-abcdefgh";
    let unavailable = async || {
        let refused = json_of(&server, Method::GET, path, 500).await;
        let error = &refused["errors"][0];
        assert_eq!(error["code"], "log_failed", "{refused}");
        assert_eq!(error["detail"], "request observation retention unavailable");
    };
    unavailable().await;
    std::fs::remove_dir_all(&dir).unwrap();
    unavailable().await;
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("v1-chat-2026-12-01T100000-abcdefgh.log"), "recorded").unwrap();
    let (status, _, body) = server.call(Method::GET, path, Some(KEY)).await;
    assert_eq!((status.as_u16(), body.as_str()), (200, "recorded"));
}

#[tokio::test]
async fn log_downloads_keep_file_metadata_without_advertising_ranges() {
    let server = kept().await;
    for path in [ERROR_LOG_PATH, "/admin/v0/logs/requests/cccc3333"] {
        let (status, headers, body) = server.call(Method::GET, path, Some(KEY)).await;
        assert_eq!(status, 200);
        assert!(!body.is_empty());
        assert!(headers.contains_key(header::CONTENT_DISPOSITION));
        assert!(headers.contains_key(header::LAST_MODIFIED));
        assert!(!headers.contains_key(header::ACCEPT_RANGES));
    }
}
