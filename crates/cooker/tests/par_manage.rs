//! Management access control, secret exposure and routing on the real `cooker` listener.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use wreq::Method;

#[path = "par_manage/error_logs.rs"]
mod error_logs;

const KEY: &str = "fake-management-only";
const DEADLINE: Duration = Duration::from_secs(20);

struct Service {
    child: Child,
    base: String,
    log: Arc<Mutex<String>>,
    client: wreq::Client,
    root: tempfile::TempDir,
}

/// Appends a child stream to `log`; `ready` receives the listen address once it is printed.
fn collect(
    stream: impl std::io::Read + Send + 'static,
    log: Arc<Mutex<String>>,
    mut ready: Option<tokio::sync::oneshot::Sender<String>>,
) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            log.lock().unwrap().push_str(&format!("{line}\n"));
            if let Some(address) = line.strip_prefix("cooker: listening on ")
                && let Some(ready) = ready.take()
            {
                let _ = ready.send(address.to_owned());
            }
        }
    });
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A private directory with local catalog sources and a `config.yaml`.
fn private_directory(catalog: Option<&str>, extra: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("logs")).unwrap();
    let file = |name: &str, data: &[u8]| {
        let path = root.path().join(name);
        std::fs::write(&path, data).unwrap();
        serde_json::to_string(&path).unwrap()
    };
    let general = file("general.json", ck_provider::registry::MODELS_JSON.as_bytes());
    let codex = file(
        "codex.json",
        ck_provider::registry::codex_client_models::CLIENT_MODELS_JSON.as_bytes(),
    );
    let devin = file("devin.json", ck_provider::registry::devin::EMBEDDED);
    let general = catalog.map_or(general, |url| serde_json::to_string(url).unwrap());
    std::fs::write(
        root.path().join("config.yaml"),
        format!(
            "server: {{host: 127.0.0.1, port: 0}}\nmanagement: {{secret-key: {KEY}}}\n\
             access: {{api-keys: [fake-client]}}\n\
             models: {{catalog: {general}, codex-catalog: {codex}, devin-catalog: {devin}}}\n\
             api-keys:\n  claude:\n    - base-url: http://127.0.0.1:9\n      keys: [{{api-key: fake-upstream-key}}]\n{extra}"
        ),
    )
    .unwrap();
    root
}

impl Service {
    /// Starts `cooker` on a private directory; `catalog` overrides the general catalog source.
    async fn start(catalog: Option<&str>, extra: &str) -> Service {
        Service::start_in(private_directory(catalog, extra)).await
    }

    async fn start_in(root: tempfile::TempDir) -> Service {
        let mut child = Command::new(env!("CARGO_BIN_EXE_cooker"))
            .args(["--config", "config.yaml"])
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env("CK_NO_UPDATE_CHECK", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (ready, listening) = tokio::sync::oneshot::channel();
        collect(child.stdout.take().unwrap(), log.clone(), None);
        collect(child.stderr.take().unwrap(), log.clone(), Some(ready));
        // Owns the child before the wait, so a startup timeout still reaps it.
        let mut service = Service {
            child,
            base: String::new(),
            log,
            client: wreq::Client::builder().no_proxy().timeout(DEADLINE).build().unwrap(),
            root,
        };
        let address = tokio::time::timeout(DEADLINE, listening)
            .await
            .expect("cooker did not listen")
            .expect("cooker exited before listening");
        service.base = format!("http://{address}");
        service
    }

    /// A chat request with the fixture's client key; answers the status and body.
    async fn chat(&self, model: &str) -> (u16, String) {
        let response = self
            .request(
                Method::POST,
                "/v1/chat/completions",
                &[("authorization", "Bearer fake-client")],
            )
            .json(&json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    fn request(&self, method: Method, path: &str, headers: &[(&str, &str)]) -> wreq::RequestBuilder {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request
    }

    /// What a write to the resource at `path` names: its revision, or that it is new.
    async fn condition(&self, path: &str) -> (&'static str, String) {
        let bearer = format!("Bearer {KEY}");
        let read = self.request(Method::GET, path, &[("authorization", &bearer)]);
        match read.send().await.unwrap().headers().get("etag") {
            Some(tag) => ("if-match", tag.to_str().unwrap().to_owned()),
            None => ("if-none-match", "*".into()),
        }
    }

    async fn status(&self, method: Method, path: &str, headers: &[(&str, &str)]) -> u16 {
        self.request(method, path, headers)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    /// Signs in with the management key and returns the `Cookie` header value.
    async fn sign_in(&self) -> String {
        let bearer = format!("Bearer {KEY}");
        let response = self
            .request(Method::POST, "/admin/v0/session", &[("authorization", &bearer)])
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 204);
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.ends_with("HttpOnly; SameSite=Strict"), "{cookie}");
        cookie.split(';').next().unwrap().to_owned()
    }
}

const CONFIG: &str = "/admin/v0/config/effective";
type Headers<'a> = &'a [(&'a str, &'a str)];

#[tokio::test]
async fn dashboard_session_is_same_origin_only_and_ends_with_the_secret() {
    let service = Service::start(None, "").await;
    let cookie = service.sign_in().await;
    let session: [(&str, &str); 2] = [("cookie", &cookie), ("x-ck-dashboard", "1")];
    let cross: [(&str, &str); 3] = [session[0], session[1], ("sec-fetch-site", "cross-site")];
    let sibling: [(&str, &str); 4] = [
        session[0],
        session[1],
        ("sec-fetch-site", "same-site"),
        ("origin", "http://127.0.0.1:1"),
    ];
    let wrong_bearer: [(&str, &str); 3] = [session[0], session[1], ("authorization", "Bearer wrong")];
    let other_header: [(&str, &str); 1] = [("x-management-key", KEY)];
    let cases: [(&str, Method, &str, Headers, u16); 7] = [
        ("cookie reads", Method::GET, CONFIG, &session, 200),
        (
            "cookie without the dashboard header",
            Method::GET,
            CONFIG,
            &session[..1],
            403,
        ),
        ("cross-site write", Method::POST, "/admin/v0/config/apply", &cross, 403),
        ("sibling-origin read", Method::GET, CONFIG, &sibling, 403),
        ("bearer ignores the cookie", Method::GET, CONFIG, &wrong_bearer, 401),
        ("only a bearer carries the key", Method::GET, CONFIG, &other_header, 401),
        ("no credential", Method::GET, CONFIG, &[], 401),
    ];
    for (name, method, path, headers, want) in cases {
        assert_eq!(service.status(method, path, headers).await, want, "{name}");
    }
    let read = service.request(Method::GET, CONFIG, &session).send().await.unwrap();
    assert_eq!(read.headers()["cache-control"], "no-store");
    assert_eq!(read.headers()["access-control-allow-origin"], "*");
    assert!(read.headers().get("access-control-allow-credentials").is_none());
    // The preflight another origin needs before adding the dashboard's header: `*` covers
    // only requests without credentials, so a credentialed one carrying the cookie fails. The
    // key's own header is named, for a site in `management.allowed-hosts`.
    let asking = [
        ("origin", "http://127.0.0.1:1"),
        ("access-control-request-method", "GET"),
        ("access-control-request-headers", "x-ck-dashboard"),
    ];
    let preflight = service.request(Method::OPTIONS, CONFIG, &asking).send().await.unwrap();
    assert_eq!(preflight.status().as_u16(), 204);
    assert_eq!(preflight.headers()["access-control-allow-origin"], "*");
    assert_eq!(preflight.headers()["access-control-allow-headers"], "*, Authorization");
    assert!(preflight.headers().get("access-control-allow-credentials").is_none());

    let export = service
        .request(Method::GET, "/admin/v0/config/export", &session)
        .send()
        .await
        .unwrap();
    let export = export.text().await.unwrap();
    assert!(
        !export.contains(KEY) && !export.contains("fake-upstream-key"),
        "{export}"
    );

    let path = "/admin/v0/config/resources/setting/management";
    let (name, revision) = service.condition(path).await;
    let patched = service
        .request(Method::PATCH, path, &session)
        .header(name, revision)
        .json(&json!({"secret-key": "fake-rotated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(patched.status().as_u16(), 200);
    assert_eq!(service.status(Method::GET, CONFIG, &session).await, 401, "old session");
    for (key, want) in [(KEY, 401), ("fake-rotated", 200)] {
        let bearer = format!("Bearer {key}");
        let got = service.status(Method::GET, CONFIG, &[("authorization", &bearer)]).await;
        assert_eq!(got, want, "{key}");
    }
}

/// The setting takes effect without a restart, for the site and for the host name, and a bad
/// entry is refused by name.
#[tokio::test]
async fn allowed_hosts_open_management_to_a_site_and_a_name_at_once() {
    let service = Service::start(None, "").await;
    let bearer = format!("Bearer {KEY}");
    let key = ("authorization", bearer.as_str());
    let site = [
        key,
        ("origin", "https://panel.example"),
        ("sec-fetch-site", "cross-site"),
    ];
    let name = [key, ("host", "router.example:8317")];
    let patch = async |hosts: Value| {
        let path = "/admin/v0/config/resources/setting/management";
        let (name, revision) = service.condition(path).await;
        service
            .request(Method::PATCH, path, &[key])
            .header(name, revision)
            .json(&json!({"allowed-hosts": hosts}))
            .send()
            .await
            .unwrap()
    };
    for (hosts, want) in [
        (json!([]), [403, 403]),
        (json!(["panel.example"]), [200, 403]),
        (json!(["panel.example", "router.example:8317"]), [200, 200]),
        (json!([]), [403, 403]),
    ] {
        assert_eq!(patch(hosts.clone()).await.status().as_u16(), 200, "{hosts}");
        let got = [
            service.status(Method::GET, CONFIG, &site).await,
            service.status(Method::GET, CONFIG, &name).await,
        ];
        assert_eq!(got, want, "{hosts}");
    }
    let refused = patch(json!(["https://panel.example"])).await;
    assert_eq!(refused.status().as_u16(), 422);
    let body: Value = refused.json().await.unwrap();
    let error = &body["errors"][0];
    assert_eq!(
        (&error["resource"], &error["pointer"]),
        (&json!("setting/management"), &json!("/allowed-hosts/0")),
        "{error}"
    );

    // A client's own preflight is answered as before.
    let asking = [
        ("origin", "https://panel.example"),
        ("access-control-request-method", "POST"),
    ];
    let inference = service.request(Method::OPTIONS, "/v1/chat/completions", &asking);
    let inference = inference.send().await.unwrap();
    assert_eq!(inference.headers()["access-control-allow-headers"], "*");
}

#[tokio::test]
async fn five_failed_sign_ins_ban_the_key_and_the_live_cookie() {
    let service = Service::start(None, "").await;
    // A stale cookie is not a guess at the key and never counts.
    for _ in 0..6 {
        let stale = [("cookie", "cooker_session=stale"), ("x-ck-dashboard", "1")];
        assert_eq!(service.status(Method::GET, CONFIG, &stale).await, 401);
    }
    let cookie = service.sign_in().await;
    for _ in 0..5 {
        let wrong = [("authorization", "Bearer wrong")];
        assert_eq!(service.status(Method::POST, "/admin/v0/session", &wrong).await, 401);
    }
    let bearer = format!("Bearer {KEY}");
    assert_eq!(
        service.status(Method::GET, CONFIG, &[("authorization", &bearer)]).await,
        403
    );
    let session = [("cookie", cookie.as_str()), ("x-ck-dashboard", "1")];
    assert_eq!(service.status(Method::GET, CONFIG, &session).await, 403);
}

#[tokio::test]
async fn unknown_and_removed_routes_stay_guarded_and_the_open_callback_is_bounded() {
    let service = Service::start(None, "").await;
    let bearer = format!("Bearer {KEY}");
    let key = [("authorization", bearer.as_str())];
    let client = [("authorization", "Bearer fake-client")];
    let cases: [(Method, &str, Headers, u16); 7] = [
        (Method::HEAD, "/v0/management/nothing", &[], 401),
        (Method::HEAD, "/v0/management/nothing", &key, 404),
        (Method::GET, "/v8/management/plugins", &key, 404),
        (Method::POST, "/v8/management/plugins/store/demo/install", &key, 404),
        (Method::GET, "/v1/models", &[], 401),
        (Method::HEAD, "/v1/models", &client, 404),
        (Method::HEAD, "/healthz", &[], 200),
    ];
    for (method, path, headers, want) in cases {
        let label = format!("{method} {path}");
        assert_eq!(service.status(method, path, headers).await, want, "{label}");
    }
    // Just over the callback's 64 KiB limit: a far larger body can lose the answer to a broken pipe.
    let body = format!(r#"{{"state":"s","code":"{}"}}"#, "x".repeat(64 * 1024));
    let response = service
        .request(Method::POST, "/admin/v0/sign-ins/callback", &[])
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
}

#[tokio::test]
async fn a_failing_catalog_source_keeps_the_catalog_and_logs_no_url() {
    const MODEL: &str = "claude-par-manage-published";
    let mut catalog: Value = serde_json::from_str(ck_provider::registry::MODELS_JSON).unwrap();
    let mut model = catalog["claude"][0].clone();
    model["id"] = MODEL.into();
    catalog["claude"].as_array_mut().unwrap().push(model);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://alice:fake-url-secret@{}", listener.local_addr().unwrap());
    let [good, bad] = ["catalog", "broken"].map(|name| format!("{origin}/{name}.json?token=fake-url-secret"));
    // Every path but the good catalog's answers 500.
    let routes = axum::Router::new()
        .route(
            "/catalog.json",
            axum::routing::get(move || async move { axum::Json(catalog) }),
        )
        .fallback(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR });
    let source = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let service = Service::start(Some(&good), "").await;
    let listed = || async {
        let response = service
            .request(Method::GET, "/v1/models", &[("authorization", "Bearer fake-client")])
            .send()
            .await
            .unwrap();
        response.text().await.unwrap().contains(MODEL)
    };
    tokio::time::timeout(DEADLINE, async {
        while !listed().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the source's catalog is published");
    let bearer = format!("Bearer {KEY}");
    let path = "/admin/v0/config/resources/setting/models";
    let (name, revision) = service.condition(path).await;
    let moved = service
        .request(Method::PATCH, path, &[("authorization", &bearer)])
        .header(name, revision)
        .json(&json!({"catalog": bad}))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status().as_u16(), 200);
    tokio::time::timeout(DEADLINE, async {
        while !service.log.lock().unwrap().contains("catalog refresh failed") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the failed refresh is logged");
    assert!(listed().await, "the published model left the catalog");
    let log = service.log.lock().unwrap().clone();
    assert!(!log.contains("fake-url-secret"), "{log}");
    source.abort();
}

/// `oauth.request-scoped-errors` decides what an OAuth account's matching failure does.
#[test]
fn oauth_request_scoped_error_rules_from_the_config_apply() {
    let config = ck_config::Config::parse(
        "oauth:\n  request-scoped-errors:\n    aistudio:\n      - {status: 400, match: [overloaded], action: continue}\n",
    )
    .unwrap();
    let rules = ck_provider::candidate::Rules::new(config.routing(), &config);
    let account = ck_provider::credential::Credential::relay_session("aistudio");
    let error = ck_provider::exec::ExecError::local(400, ck_provider::exec::FailureScope::Credential, "overloaded");
    let action = rules.error_action(&account, &error);
    assert!(action.matched && !action.stop && !action.cooldown, "{action:?}");
}

/// The same rules written over the management API move a chat request to the next account.
#[tokio::test]
async fn oauth_request_scoped_error_rules_written_over_management_move_to_the_next_account() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", listener.local_addr().unwrap());
    // Whichever account calls first is the failing one, so the rotation order does not matter.
    let tokens = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls = tokens.clone();
    let reply = move |headers: axum::http::HeaderMap| async move {
        let token = headers["authorization"].to_str().unwrap().to_owned();
        let mut calls = calls.lock().unwrap();
        calls.push(token.clone());
        if token == calls[0] {
            let error = json!({"error": {"message": "overloaded", "type": "invalid_request_error"}});
            (axum::http::StatusCode::BAD_REQUEST, axum::Json(error))
        } else {
            (axum::http::StatusCode::OK, axum::Json(completion()))
        }
    };
    let upstream = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(reply))
            .await
            .unwrap()
    });
    let service = Service::start(None, "").await;
    let bearer = format!("Bearer {KEY}");
    let key = [("authorization", bearer.as_str())];
    for name in ["a", "b"] {
        let path = format!("/admin/v0/credentials?name=kimi-{name}.json");
        let uploaded = service
            .request(Method::POST, &path, &key)
            .header("if-none-match", "*")
            .json(&json!({"type": "kimi", "access_token": format!("fake-{name}"), "base_url": upstream_url}))
            .send()
            .await
            .unwrap();
        assert_eq!(uploaded.status().as_u16(), 200, "{name}");
    }
    let rules =
        json!({"request-scoped-errors": {"Kimi": [{"status": 400, "match": ["overloaded"], "action": "continue"}]}});
    let path = "/admin/v0/config/resources/setting/oauth";
    let (name, revision) = service.condition(path).await;
    let written = service
        .request(Method::PUT, path, &key)
        .header(name, revision)
        .json(&json!({"spec": rules}))
        .send()
        .await
        .unwrap();
    let status = written.status().as_u16();
    assert_eq!(status, 200, "{}", written.text().await.unwrap());
    let (status, body) = service.chat("kimi-k2").await;
    let tokens = tokens.lock().unwrap().clone();
    assert_eq!(status, 200, "{body} after {tokens:?}");
    assert!(tokens.len() == 2 && tokens[0] != tokens[1], "{tokens:?}");
    upstream.abort();
}

/// Sends `smart(xhigh)` through a router whose only target is `top`, configured with
/// `thinking` (empty for the default low/medium/high), and returns what `top`'s upstream got.
async fn routed_xhigh(thinking: &str) -> (u16, String, Option<Value>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(None));
    let record = seen.clone();
    let reply = move |axum::Json(request): axum::Json<Value>| async move {
        if request["model"] == "up-top" {
            *record.lock().unwrap() = Some(request);
        }
        axum::Json(completion())
    };
    let upstream = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(reply))
            .await
            .unwrap()
    });
    let extra = format!(
        "  openai-compatibility:\n    - name: acme\n      base-url: {upstream_url}\n      keys: [{{api-key: fake-upstream-key}}]\n      models: [{{name: up-top, alias: top{thinking}}}, {{name: up-judge, alias: judge}}]\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\n"
    );
    let service = Service::start(None, &extra).await;
    for model in ["top", "smart"] {
        let (status, body) = service.chat(model).await;
        assert_eq!(status, 200, "{model}: {body}");
    }
    *seen.lock().unwrap() = None;
    let (status, body) = service.chat("smart(xhigh)").await;
    upstream.abort();
    let request = seen.lock().unwrap().take();
    (status, body, request)
}

fn completion() -> Value {
    json!({"id": "c1", "object": "chat.completion", "created": 1, "model": "up",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]})
}

/// A client's effort suffix on a router name rides on a route listed without one.
#[tokio::test]
async fn a_client_effort_suffix_on_a_router_name_reaches_a_model_that_supports_it() {
    let (status, body, request) = routed_xhigh(", thinking: {levels: [low, medium, high, xhigh]}").await;
    assert_eq!(status, 200, "{body}");
    let request = request.expect("the target's upstream was called");
    assert_eq!(request["model"], "up-top");
    assert_eq!(request["reasoning_effort"], "xhigh", "{request}");
}

/// A level the target lacks snaps to its nearest one and is never refused.
#[tokio::test]
async fn an_unsupported_effort_suffix_on_a_router_name_snaps_to_the_nearest_level() {
    let (status, body, request) = routed_xhigh("").await;
    assert_eq!(status, 200, "{body}");
    let request = request.expect("the target's upstream was called");
    assert_eq!(request["model"], "up-top");
    assert_eq!(request["reasoning_effort"], "high", "{request}");
}
