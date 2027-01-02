//! The structured `error-*.log` file of a failed inference request.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use axum::response::IntoResponse as _;

use super::*;

/// In the prompt, the query, a path parameter, the refused key and the upstream's error.
const MARKER: &str = "marker-7f3a";
const CHAT: &str = "/v1/chat/completions";
const CLIENT: (&str, &str) = ("authorization", "Bearer fake-client");
const LIST: &str = "/admin/v0/logs/errors";
const DRAIN: &str = "/admin/v0/usage/queue/drain";

/// One held request: `arrived` as the upstream gets it, a permit of `release` to answer.
struct Held {
    arrived: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
}

impl Default for Held {
    fn default() -> Self {
        Held {
            arrived: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}

/// An upstream that answers with the status its model names, and `cooker` with two accounts
/// on it. `up-mixed` answers 500 to the first key and 503 to the second, `up-empty` an empty
/// event stream, and `up-held` 500 once `held` is released.
async fn service(logs: &str) -> Service {
    service_held(logs, Arc::default()).await
}

async fn service_held(logs: &str, held: Arc<Held>) -> Service {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let reply = move |headers: axum::http::HeaderMap, axum::Json(request): axum::Json<Value>| {
        let held = held.clone();
        async move {
            let status = match request["model"].as_str().unwrap().strip_prefix("up-").unwrap() {
                "empty" => return ([("content-type", "text/event-stream")], "").into_response(),
                "mixed" if headers["authorization"] == "Bearer fake-upstream-key-1" => "500",
                "mixed" => "503",
                "held" => {
                    held.arrived.notify_one();
                    held.release.acquire().await.unwrap().forget();
                    "500"
                }
                status => status,
            };
            let status = axum::http::StatusCode::from_bytes(status.as_bytes()).unwrap();
            let error = json!({"error": {"message": format!("refused {MARKER}"), "type": MARKER}});
            (status, axum::Json(if status == 200 { completion() } else { error })).into_response()
        }
    };
    tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(reply))
            .await
            .unwrap()
    });
    let models = ["200", "499", "500", "mixed", "empty", "held"]
        .map(|s| format!("{{name: up-{s}, alias: m{s}}}"))
        .join(", ");
    let extra = format!(
        "  openai-compatibility:\n    - name: acme\n      base-url: {url}\n      keys: [{{api-key: fake-upstream-key-1}}, {{api-key: fake-upstream-key-2}}]\n      models: [{models}]\n    - name: dead\n      base-url: http://127.0.0.1:9/v1\n      keys: [{{api-key: fake-upstream-key-3}}]\n      models: [{{name: up-dead, alias: dead}}]\n{logs}"
    );
    Service::start(None, &extra).await
}

impl Service {
    fn logs(&self) -> PathBuf {
        self.root.path().join("logs")
    }

    /// Finished files only: one still being written has a `.tmp` name.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.logs())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.ends_with(".tmp"))
            .collect();
        names.sort();
        names
    }

    /// Fails one request on its key, which cools no account down, and waits for its file,
    /// which the response does not.
    async fn failure(&self) -> String {
        let before = self.names();
        self.refuse().await;
        self.added(&before).await
    }

    async fn refuse(&self) {
        assert_eq!(self.status(Method::POST, CHAT, &[]).await, 401);
    }

    async fn added(&self, before: &[String]) -> String {
        for _ in 0..500 {
            let names = self.names();
            if let Some(name) = names.iter().find(|n| !before.contains(n)) {
                return name.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no error log: {}", self.log.lock().unwrap());
    }

    async fn ask(&self, model: &str) -> u16 {
        self.request(Method::POST, &format!("{CHAT}?q={MARKER}"), &[CLIENT])
            .json(&json!({"model": model, "messages": [{"role": "user", "content": MARKER}]}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn read(&self, path: &str) -> (u16, String) {
        let bearer = format!("Bearer {KEY}");
        let response = self
            .request(Method::GET, path, &[("authorization", &bearer)])
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    async fn reload(&self, logs: Value) {
        let bearer = format!("Bearer {KEY}");
        let path = "/admin/v0/config/resources/setting/observability";
        let (name, revision) = self.condition(path).await;
        let written = self
            .request(Method::PUT, path, &[("authorization", &bearer)])
            .header(name, revision)
            .json(&json!({"spec": {"logs": logs}}))
            .send()
            .await
            .unwrap();
        let status = written.status().as_u16();
        assert_eq!(status, 200, "{}", written.text().await.unwrap());
    }

    fn facts(&self, name: &str) -> Value {
        let text = std::fs::read_to_string(self.logs().join(name)).unwrap();
        for secret in [MARKER, "fake-client", "fake-upstream-key", "refused"] {
            assert!(!text.contains(secret) && !name.contains(secret), "{name}: {text}");
        }
        serde_json::from_str(&text).unwrap()
    }
}

#[tokio::test]
async fn a_failed_request_leaves_one_file_with_the_facts_of_both_attempts() {
    let service = service("").await;
    assert_eq!(service.ask("m200").await, 200);
    assert_eq!(service.ask("m499").await, 499);
    let status = service.ask("mmixed").await;
    let name = service.added(&[]).await;
    assert_eq!(service.names(), [name.as_str()], "only the failure is logged");
    let mode = std::fs::metadata(service.logs().join(&name))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let mut facts = service.facts(&name);
    println!("{name}\n{facts:#}");
    let fields = facts.as_object_mut().unwrap();
    let id = fields.remove("request_id").unwrap();
    let id = id.as_str().unwrap();
    assert!(
        name.starts_with("error-v1-chat-completions-") && name.ends_with(&format!("-{}.log", &id[28..])),
        "{name} {id}"
    );
    let time = fields.remove("time").unwrap();
    let time = time.as_str().unwrap();
    assert!(time.len() == 29 && time.as_bytes()[10] == b'T', "{time}");
    assert!(fields.remove("elapsed_ms").unwrap().is_u64());
    // The client's status is the last attempt's; the two keys answer differently.
    let other = if status == 500 { 503 } else { 500 };
    let attempt = |upstream_status: u16| {
        json!({"provider": "openai-compatible-acme", "credential": "acme", "model": "up-mixed",
            "upstream_status": upstream_status, "error_class": "Credential"})
    };
    assert_eq!(
        facts,
        json!({"method": "POST", "route": CHAT, "status": status,
            "attempts": [attempt(other), attempt(status)]})
    );

    let text = std::fs::read_to_string(service.logs().join(&name)).unwrap();
    let (status, listed) = service.read(LIST).await;
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!((status, &listed["files"][0]["name"]), (200, &json!(name)), "{listed}");
    assert_eq!(service.read(&format!("{LIST}/{name}")).await, (200, text));
}

#[tokio::test]
async fn a_failed_request_is_downloaded_by_id() {
    let service = service("").await;
    let name = service.failure().await;
    let id = service.facts(&name)["request_id"].as_str().unwrap().to_owned();
    let text = std::fs::read_to_string(service.logs().join(&name)).unwrap();
    let path = format!("/admin/v0/logs/requests/{id}");
    assert_eq!(service.read(&path).await, (200, text));
}

/// Refusals before any attempt are logged.
#[tokio::test]
async fn a_request_refused_before_an_account_leaves_a_file_without_attempts() {
    let service = service("observability: {logs: {error-logs-max-files: 20}}\n").await;
    let gemini = format!("/v1beta/models/{MARKER}:generateContent");
    let unknown = format!("/v1/{MARKER}");
    let wrong = format!("Bearer {MARKER}");
    let made_up = Method::from_bytes(MARKER.as_bytes()).unwrap();
    let body = format!("{{\"{MARKER}");
    let upgrade = [("authorization", wrong.as_str()), ("upgrade", "websocket")];
    for (method, path, headers, status, route, prefix) in [
        (
            Method::POST,
            CHAT,
            &[("authorization", wrong.as_str())][..],
            401,
            CHAT,
            "error-v1-chat-completions-2",
        ),
        (Method::POST, CHAT, &[CLIENT], 400, CHAT, "error-v1-chat-completions-2"),
        (
            Method::POST,
            &gemini,
            &[CLIENT],
            400,
            "/v1beta/models/{*action}",
            "error-v1beta-models-action-2",
        ),
        (Method::POST, &unknown, &[CLIENT], 404, "unmatched", "error-unmatched-2"),
        (made_up, CHAT, &[CLIENT], 405, "unmatched", "error-unmatched-2"),
        (
            Method::GET,
            "/v1/responses",
            &upgrade,
            401,
            "/v1/responses",
            "error-v1-responses-2",
        ),
    ] {
        let before = service.names();
        let response = service
            .request(method, path, headers)
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status, "{path}");
        let name = service.added(&before).await;
        let facts = service.facts(&name);
        assert!(name.starts_with(prefix), "{name}");
        assert_eq!((&facts["route"], &facts["status"]), (&json!(route), &json!(status)));
        assert_eq!(facts["attempts"], json!([]));
    }
    for (model, attempts) in [
        (MARKER.to_owned(), 0),
        (format!("m500({MARKER})({MARKER})"), 0),
        (format!("m500({MARKER})"), 2),
    ] {
        let before = service.names();
        service.ask(&model).await;
        let facts = service.facts(&service.added(&before).await);
        assert_eq!(
            facts["attempts"].as_array().unwrap().len(),
            attempts,
            "{model}: {facts}"
        );
    }
    // A plain GET and a management request are not logged.
    let count = service.names().len();
    assert_eq!(service.status(Method::GET, "/v1/models", &[]).await, 401);
    assert_eq!(service.status(Method::POST, DRAIN, &[]).await, 401);
    service.failure().await;
    assert_eq!(service.names().len(), count + 1);
}

#[tokio::test]
async fn the_limit_removes_the_oldest_error_log_and_follows_a_reload() {
    let service = service("observability: {logs: {error-logs-max-files: 2}}\n").await;
    let old = SystemTime::now() - Duration::from_secs(3600);
    let kept = ["error-note.txt", "error-obs1-x.log", "main.log"];
    for name in kept.iter().chain(&["error-v1-old-2026-01-01T000000-00000000.log"]) {
        let file = std::fs::File::create(service.logs().join(name)).unwrap();
        file.set_modified(old).unwrap();
    }
    let errors = || {
        let names = service.names();
        assert!(kept.iter().all(|k| names.iter().any(|n| n == k)), "{names:?}");
        names
            .into_iter()
            .filter(|n| !kept.contains(&n.as_str()))
            .collect::<Vec<_>>()
    };
    let count = |want: usize| {
        let errors = &errors;
        async move {
            for _ in 0..500 {
                if errors().len() == want {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("want {want}: {:?}", errors());
        }
    };
    let first = service.failure().await;
    let second = service.failure().await;
    count(2).await;
    assert!(
        errors().contains(&first) && errors().contains(&second),
        "the old file goes first"
    );
    // Files written within one clock tick have the same age, and then either may go.
    let file = std::fs::File::options()
        .write(true)
        .open(service.logs().join(&first))
        .unwrap();
    file.set_modified(old).unwrap();
    let third = service.failure().await;
    count(2).await;
    assert!(
        errors().contains(&second) && errors().contains(&third),
        "{:?}",
        errors()
    );

    // 0 writes and removes nothing; the next failure proves it.
    service.reload(json!({"error-logs-max-files": 0})).await;
    assert_eq!(service.ask("m500").await, 500);
    service.reload(json!({"error-logs-max-files": 9})).await;
    let fourth = service.failure().await;
    let mut want = vec![second, third, fourth];
    want.sort();
    assert_eq!(errors(), want);

    // Negative and unset are 10.
    service.reload(json!({"error-logs-max-files": -1})).await;
    for _ in 0..9 {
        service.failure().await;
    }
    count(10).await;
    service.reload(json!({})).await;
    let last = service.failure().await;
    count(10).await;
    assert!(errors().contains(&last));
}

#[tokio::test]
async fn an_attempt_no_upstream_answered_has_no_upstream_status() {
    let service = service("").await;
    let status = service.ask("dead").await;
    let facts = service.facts(&service.added(&[]).await);
    assert_eq!(facts["status"], status);
    let attempt = json!({"provider": "openai-compatible-dead", "credential": "dead", "model": "up-dead",
        "upstream_status": null, "error_class": "Transport"});
    assert_eq!(facts["attempts"][0], attempt);
}

#[tokio::test]
async fn an_empty_stream_keeps_the_status_the_upstream_answered_with() {
    let service = service("").await;
    let status = service
        .request(Method::POST, CHAT, &[CLIENT])
        .json(&json!({"model": "mempty", "stream": true,
            "messages": [{"role": "user", "content": MARKER}]}))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 502);
    let facts = service.facts(&service.added(&[]).await);
    let attempts = facts["attempts"].as_array().unwrap();
    assert!(!attempts.is_empty(), "{facts}");
    assert!(attempts.iter().all(|a| a["upstream_status"] == 200), "{facts}");
}

/// An in-flight failure leaves an error file even when request logging changes during it.
#[tokio::test]
async fn a_request_log_reload_during_a_request_keeps_the_error_log() {
    for on_arrival in [true, false] {
        let held = Arc::new(Held::default());
        let service = service_held("", held.clone()).await;
        service.reload(json!({"request-log": on_arrival})).await;
        let changed = async {
            tokio::time::timeout(Duration::from_secs(30), held.arrived.notified())
                .await
                .expect("the upstream got the request");
            service.reload(json!({"request-log": !on_arrival})).await;
            // More than the request can have attempts.
            held.release.add_permits(100);
        };
        let (status, ()) = tokio::join!(service.ask("mheld"), changed);
        assert_eq!(status, 500);
        let name = service.added(&[]).await;
        let facts = service.facts(&name);
        assert_eq!(facts["status"], status, "on arrival: {on_arrival}");
        assert_eq!(facts["attempts"][0]["model"], "up-held");
        assert_eq!(service.names(), [name.as_str()], "on arrival: {on_arrival}");
    }
}

/// Request observations cover only some routes, so `request-log` takes no error file away.
#[tokio::test]
async fn request_logging_keeps_the_error_log() {
    let service = service("observability: {logs: {request-log: true}}\n").await;
    assert_eq!(service.status(Method::POST, "/v1/messages", &[]).await, 401);
    let name = service.added(&[]).await;
    let facts = service.facts(&name);
    assert_eq!(facts["route"], "/v1/messages");
    let text = std::fs::read_to_string(service.logs().join(&name)).unwrap();
    let path = format!("/admin/v0/logs/requests/{}", facts["request_id"].as_str().unwrap());
    assert_eq!(service.read(&path).await, (200, text));
}

#[tokio::test]
async fn first_run_file_logging_uses_the_startup_log_directory() {
    let root = private_directory(None, "");
    std::fs::remove_dir(root.path().join("logs")).unwrap();
    let service = Service::start_in(root).await;
    // A newly writable local directory must not change where the API reads or writes.
    std::fs::create_dir(service.logs()).unwrap();
    service.reload(json!({"logging-to-file": true})).await;
    assert_eq!(service.status(Method::POST, "/v1/messages", &[]).await, 401);
    let (status, log) = service.read("/admin/v0/logs").await;
    assert_eq!(status, 200, "{log}");
    let log: Value = serde_json::from_str(&log).unwrap();
    assert!(
        log["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| { line.as_str().unwrap().ends_with("\"/v1/messages\"") }),
        "{log}"
    );
    assert!(!service.logs().join("main.log").exists());
}

#[tokio::test]
async fn commercial_mode_writes_no_error_log() {
    let root = private_directory(None, "");
    let config = root.path().join("config.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("port: 0", "port: 0, commercial-mode: true")).unwrap();
    let service = Service::start_in(root).await;
    for _ in 0..3 {
        service.refuse().await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(service.names().is_empty(), "{:?}", service.names());
}

#[tokio::test]
async fn a_failed_write_warns_once_and_keeps_the_response() {
    let service = service("").await;
    std::fs::remove_dir(service.logs()).unwrap();
    std::fs::write(service.logs(), "").unwrap();
    assert_eq!(service.ask("m500").await, 500);
    let warnings = || service.log.lock().unwrap().matches("failed to write error log").count();
    for _ in 0..500 {
        if warnings() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(warnings(), 1);
    assert_eq!(service.ask("m200").await, 200);
}
