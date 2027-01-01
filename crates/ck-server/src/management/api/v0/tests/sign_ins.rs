//! The sign-ins through the served router, against providers on loopback only.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::time::Duration;

use super::*;
use crate::observability::capture::dispatcher::Dispatcher;
use crate::store::credential_store::CredentialDb;

mod address;
mod antigravity;
mod browser;
mod copilot;
mod device;
mod logs;
mod mixed;
mod quota;
mod siwc;
mod whole;

const START: &str = "/admin/v0/sign-ins";
const CALLBACK: &str = "/admin/v0/sign-ins/callback";
const IMPORT: &str = "/admin/v0/credentials/imports";
/// An unsigned token for `sign-in@example.invalid`.
const ID_TOKEN: &str = "eyJhbGciOiJub25lIn0.eyJlbWFpbCI6InNpZ24taW5AZXhhbXBsZS5pbnZhbGlkIiwiaHR0cHM6Ly9hcGkub3BlbmFpLmNvbS9hdXRoIjp7ImNoYXRncHRfYWNjb3VudF9pZCI6ImZha2UtYWNjb3VudCJ9fQ.fake-signature";
const WAITS_FOR_NONE: &str = "no sign-in waits for this callback";

/// The served router whose providers are all at `login_base`.
fn with_provider(login_base: &str) -> Served {
    serving(login_base, false)
}

/// [`with_provider`], whose logins panic when they save, if `panics`. Its credentials, its
/// database and its request records are below the directory of [`Served::home`].
fn serving(login_base: &str, panics: bool) -> Served {
    let home = std::env::temp_dir().join(format!("sign-ins-{}", uuid::Uuid::new_v4()));
    for dir in [home.clone(), home.join("observations")] {
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let store = Arc::new(crate::testing::config_store(&home.join("config.db")).unwrap());
    let yaml = format!(
        "config-version: 8\naccess: {{api-keys: [fake-client]}}\n\
         observability: {{logs: {{request-log: true}}}}\n\
         api-keys: {{openai-compatibility: [{{name: up, base-url: '{login_base}/v1', \
         keys: [{{api-key: fake-upstream}}], models: [{{name: up-model, alias: up-model}}]}}]}}\n"
    );
    store.import_yaml(&yaml, "test", "fixture").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let mut cfg = store.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let executors = Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: whole::devices_at(login_base),
        openai: Default::default(),
        google: Default::default(),
    };
    let keys = ck_provider::credentials::from_config(&cfg);
    let rt = crate::testing::management_runtime_with_db(cfg, keys, executors, db);
    assert!(rt.observation.set(Dispatcher::fixture(&home, &rt.config())).is_ok());
    let options = Options {
        management_password: Some(KEY.to_owned()),
        login_base: Some(login_base.to_owned()),
        login_panic: panics,
        ..Options::default()
    };
    let state = Management::with_options(rt.clone(), store, options);
    let app = crate::app(rt.clone(), management::router(state.clone()));
    Served {
        app: crate::observability::api::router(&rt, app),
        state,
        headers: Vec::new(),
        blocked: None,
        held: None,
    }
}

fn interrupted_response(gzip: bool) -> axum::response::Response {
    use futures_util::StreamExt as _;

    let initial = futures_util::stream::iter([Ok(axum::body::Bytes::from_static(b"{}  "))]);
    let broken = futures_util::stream::once(async {
        // Let the response headers and first chunk reach the client before the connection ends.
        tokio::time::sleep(Duration::from_millis(100)).await;
        Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "test reset"))
    });
    let mut response = axum::response::Response::new(axum::body::Body::from_stream(initial.chain(broken)));
    if gzip {
        response
            .headers_mut()
            .insert("content-encoding", "gzip".parse().unwrap());
    }
    response
}

/// A server whose providers never answer.
fn offline() -> Served {
    with_provider("http://127.0.0.1:1")
}

/// A provider: its token endpoints tell `asked` and answer once `release` lets them, its device
/// endpoint answers at once.
struct Provider {
    base: String,
    asked: tokio::sync::mpsc::UnboundedReceiver<()>,
    release: Arc<tokio::sync::Semaphore>,
}

impl Provider {
    async fn new() -> Self {
        let (ask, asked) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = release.clone();
        let token = move || {
            let (ask, gate) = (ask.clone(), gate.clone());
            async move {
                let _ = ask.send(());
                gate.acquire().await.unwrap().forget();
                axum::Json(
                    json!({"access_token": "fake-access-token", "refresh_token": "fake-refresh-token",
                    "id_token": ID_TOKEN, "scope": "openid chatgpt.tokens.use.direct", "expires_in": 3600}),
                )
            }
        };
        let device = || async {
            axum::Json(json!({"device_code": "fake-device-code", "user_code": "FAKE-CODE",
                "verification_uri": "https://127.0.0.1:1/device", "expires_in": 600, "interval": 5}))
        };
        let app = Router::new()
            .route("/oauth/token", axum::routing::post(token.clone()))
            .route("/api/accounts/oauth/token", axum::routing::post(token))
            .route("/api/oauth/device_authorization", axum::routing::post(device));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base, asked, release }
    }

    async fn asked(&mut self) {
        let asked = tokio::time::timeout(Duration::from_secs(10), self.asked.recv());
        asked.await.expect("the sign-in exchanges its code").unwrap();
    }
}

/// A started sign-in: its path, its address and the state inside that.
struct Started {
    path: String,
    state: String,
    address: url::Url,
}

impl Served {
    /// The status and the body of one request from `ip`, the body null where it is not JSON.
    async fn send(&self, ip: &str, method: Method, path: &str, key: Option<&str>, body: &str) -> (u16, Value) {
        let peer = SocketAddr::new(ip.parse().unwrap(), 1);
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .extension(ConnectInfo(peer));
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// One request with the key, from this machine.
    async fn keyed(&self, method: Method, path: &str, body: &str) -> (u16, Value) {
        self.send("127.0.0.1", method, path, Some(KEY), body).await
    }

    /// One request without a key, from this machine.
    async fn open(&self, method: Method, path: &str, body: &str) -> (u16, Value) {
        self.send("127.0.0.1", method, path, None, body).await
    }

    async fn start(&self, provider: &str) -> Started {
        self.started(START, json!({"provider": provider})).await
    }

    /// The sign-in that `body`, sent to `path`, starts.
    async fn started(&self, path: &str, body: Value) -> Started {
        let (status, started) = self.keyed(Method::POST, path, &body.to_string()).await;
        assert_eq!(status, 202, "{started}");
        let id = started["id"].as_str().unwrap();
        let address = url::Url::parse(started["url"].as_str().unwrap()).unwrap();
        let state = address.query_pairs().find(|(name, _)| name == "state").unwrap().1;
        assert_ne!(state, id);
        Started {
            path: format!("{START}/{id}"),
            state: state.into_owned(),
            address: address.clone(),
        }
    }

    /// The sign-in at `path` once it is no longer pending.
    async fn ended(&self, path: &str) -> Value {
        for _ in 0..500 {
            let (status, now) = self.keyed(Method::GET, path, "").await;
            assert_eq!(status, 200, "{now}");
            if now["status"] != "pending" {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the sign-in does not end");
    }

    /// The directory of [`serving`].
    fn home(&self) -> PathBuf {
        let database = self.state.config_store().path().unwrap();
        database.parent().unwrap().to_owned()
    }

    /// Every stored credential document.
    fn stored(&self) -> Vec<(PathBuf, Vec<u8>)> {
        self.state.rt.store().credential_backend().documents().unwrap()
    }
}

/// What the first error of `answer` says.
fn said(answer: &(u16, Value)) -> (u16, &str, &str) {
    let error = &answer.1["errors"][0];
    let text = |field: &str| error[field].as_str().unwrap_or_default();
    (answer.0, text("code"), text("detail"))
}

fn pasted(state: &str, rest: &str) -> String {
    json!({"redirect_url": format!("http://localhost:1455/auth/callback?state={state}&{rest}")}).to_string()
}

#[tokio::test]
async fn a_sign_in_goes_from_its_start_to_its_end() {
    let server = offline();
    let started = server.start("CLAUDE").await;
    let (status, now) = server.keyed(Method::GET, &started.path, "").await;
    let id = started.path.rsplit('/').next().unwrap();
    assert_eq!(status, 200);
    assert_eq!(now, json!({"id": id, "provider": "claude", "status": "pending"}));

    let state = &started.state;
    for (provider, detail) in [
        ("codex", "provider does not match state"),
        // The name in the registered address is not a name of the provider here.
        ("anthropic", "provider does not match state"),
        ("bad_name", "unsupported provider"),
    ] {
        let body = json!({"state": state, "provider": provider, "code": "c"}).to_string();
        let answer = server.open(Method::POST, CALLBACK, &body).await;
        assert_eq!(said(&answer), (400, "invalid_callback", detail));
    }
    let paste = format!("{}/callback", started.path);
    let denied = pasted(state, "error=access_denied");
    let (status, body) = server.keyed(Method::POST, &paste, &denied).await;
    assert_eq!((status, body), (200, json!({"status": "ok"})));
    let ended = server.ended(&started.path).await;
    assert_eq!(
        ended,
        json!({"id": id, "provider": "claude", "status": "failed", "error": "Bad request"})
    );

    let answer = server.keyed(Method::POST, &paste, &pasted(state, "code=c")).await;
    assert_eq!(said(&answer), (409, "sign_in_not_pending", "Bad request"));
    let late = json!({"state": state, "code": "c"}).to_string();
    let answer = server.open(Method::POST, CALLBACK, &late).await;
    assert_eq!(said(&answer), (404, "not_found", WAITS_FOR_NONE));
    let (status, body) = server.keyed(Method::DELETE, &started.path, "").await;
    assert_eq!((status, body), (200, json!({"cancelled": false})));
}

#[tokio::test]
async fn token_exchange_failures_report_status_without_provider_text() {
    let refusal = || async { (axum::http::StatusCode::BAD_GATEWAY, "fake-upstream-detail") };
    let app = Router::new()
        .route("/v1/oauth/token", axum::routing::post(refusal))
        .route("/auth/cli/token", axum::routing::post(refusal));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = with_provider(&base);
    let (_, _listener) = address::listen(&server).await;
    for provider in ["claude", "devin"] {
        let started = server.start(provider).await;
        let callback = format!("{CALLBACK}?state={}&code=c", started.state);
        assert_eq!(server.open(Method::GET, &callback, "").await.0, 200);
        let ended = server.ended(&started.path).await;
        assert_eq!(ended["status"], "failed", "{ended}");
        assert_eq!(
            ended["error"],
            "Failed to exchange authorization code for tokens: HTTP 502"
        );
    }
    assert!(server.stored().is_empty());
}

#[tokio::test]
async fn a_cancelled_sign_in_is_gone() {
    let server = offline();
    let started = server.start("codex").await;
    let (status, body) = server.keyed(Method::DELETE, &started.path, "").await;
    assert_eq!((status, body), (200, json!({"cancelled": true})));
    let paste = format!("{}/callback", started.path);
    for (method, path, body) in [
        (Method::GET, &started.path, String::new()),
        (Method::DELETE, &started.path, String::new()),
        (Method::POST, &paste, pasted(&started.state, "code=c")),
    ] {
        let answer = server.keyed(method.clone(), path, &body).await;
        assert_eq!(said(&answer).1, "not_found", "{method} {path}: {}", answer.1);
    }
    let late = format!("{CALLBACK}?state={}&code=c", started.state);
    let answer = server.open(Method::GET, &late, "").await;
    assert_eq!(said(&answer), (404, "not_found", WAITS_FOR_NONE));
}

/// The answer to a state nobody knows is the one of a sign-in that has ended or has its
/// answer, and the sign-in that waits goes on waiting.
#[tokio::test]
async fn a_callback_without_a_key_is_checked_before_its_state() {
    let server = offline();
    let waiting = server.start("codex").await;
    for (body, status, code, detail) in [
        ("", 400, "invalid_body", "invalid JSON request body"),
        ("[]", 400, "invalid_body", "invalid JSON request body"),
        (r#"{"state":1}"#, 400, "invalid_body", "invalid JSON request body"),
        ("{}", 400, "invalid_callback", "state is required"),
        // A field is known by its exact name, and only once.
        (
            r#"{"STATE":"s1","Code":"c"}"#,
            400,
            "invalid_callback",
            "state is required",
        ),
        (
            r#"{"state":123,"state":"s1","code":"c"}"#,
            400,
            "invalid_body",
            "invalid JSON request body",
        ),
        (
            r#"{"state":"s1","state":null,"code":"c"}"#,
            400,
            "invalid_body",
            "invalid JSON request body",
        ),
        (r#"{"state":"x y"}"#, 400, "invalid_callback", "invalid state"),
        (
            r#"{"state":"s1"}"#,
            400,
            "invalid_callback",
            "code or error is required",
        ),
        (
            r#"{"redirect_url":":bad"}"#,
            400,
            "invalid_callback",
            "invalid redirect_url",
        ),
        (r#"{"state":"s1","code":"c"}"#, 404, "not_found", WAITS_FOR_NONE),
        (
            r#"{"state":"s1","code":"c","provider":"codex"}"#,
            404,
            "not_found",
            WAITS_FOR_NONE,
        ),
        (
            r#"{"redirect_url":"http://h.example.invalid/cb?state=s2&code=c"}"#,
            404,
            "not_found",
            WAITS_FOR_NONE,
        ),
    ] {
        let answer = server.open(Method::POST, CALLBACK, body).await;
        assert_eq!(said(&answer), (status, code, detail), "{body}");
    }
    for (query, status, detail) in [
        ("state=s1&error_description=denied", 404, WAITS_FOR_NONE),
        ("code=c", 400, "state is required"),
        ("state=s1", 400, "code or error is required"),
        ("state=a..b&code=c", 400, "invalid state"),
        ("state=s1&code=c&scope=added-by-the-provider", 404, WAITS_FOR_NONE),
        ("STATE=s1&code=c", 400, "state is required"),
        ("state=s1&state=s2&code=c&code=d", 404, WAITS_FOR_NONE),
    ] {
        let answer = server.open(Method::GET, &format!("{CALLBACK}?{query}"), "").await;
        assert_eq!((said(&answer).0, said(&answer).2), (status, detail), "{query}");
    }
    let (_, now) = server.keyed(Method::GET, &waiting.path, "").await;
    assert_eq!(now["status"], "pending");
}

#[tokio::test]
async fn a_start_names_a_provider_and_known_fields_only() {
    let server = offline();
    for (body, status, code) in [
        ("{}", 400, "invalid_body"),
        (r#"{"provider":"codex","state":"chosen"}"#, 400, "invalid_body"),
        (r#"{"provider":"nope"}"#, 404, "provider_not_found"),
        (r#"{"provider":""}"#, 404, "provider_not_found"),
        (r#"{"Provider":"codex"}"#, 400, "invalid_body"),
        (r#"{"provider":"nope","provider":"codex"}"#, 400, "invalid_body"),
    ] {
        let answer = server.keyed(Method::POST, START, body).await;
        assert_eq!((said(&answer).0, said(&answer).1), (status, code), "{body}");
    }
    let answer = server.open(Method::POST, START, r#"{"provider":"codex"}"#).await;
    assert_eq!(said(&answer).0, 401);
}

#[tokio::test]
async fn a_pasted_address_reaches_only_the_sign_in_of_its_state() {
    let server = offline();
    let (one, two) = (server.start("codex").await, server.start("codex").await);
    let paste = format!("{}/callback", one.path);
    for (body, detail) in [
        (pasted("", "code=c"), "the address has no state"),
        (pasted(&one.state, ""), "code or error is required"),
        (json!({"redirect_url": ":bad"}).to_string(), "invalid redirect_url"),
    ] {
        let answer = server.keyed(Method::POST, &paste, &body).await;
        assert_eq!(said(&answer), (400, "invalid_callback", detail), "{body}");
        assert_eq!(answer.1["errors"][0]["pointer"], "/redirect_url");
    }
    for state in [&two.state, "unknown"] {
        let answer = server.keyed(Method::POST, &paste, &pasted(state, "code=c")).await;
        assert_eq!(said(&answer), (404, "not_found", WAITS_FOR_NONE));
    }
    let answer = server.open(Method::POST, &paste, &pasted(&one.state, "code=c")).await;
    assert_eq!(said(&answer).0, 401);
    // Neither of the two was used up.
    for started in [&one, &two] {
        let (_, now) = server.keyed(Method::GET, &started.path, "").await;
        assert_eq!(now["status"], "pending");
        let paste = format!("{}/callback", started.path);
        let answer = server
            .keyed(Method::POST, &paste, &pasted(&started.state, "code=c"))
            .await;
        assert_eq!(answer, (200, json!({"status": "ok"})));
    }
}

/// The first answer counts, also while its code is still being exchanged.
#[tokio::test]
async fn a_sign_in_takes_one_callback() {
    let mut provider = Provider::new().await;
    let server = with_provider(&provider.base);
    let started = server.start("codex").await;
    let callback = format!("{CALLBACK}?state={}&code=first", started.state);
    let (status, body) = server.open(Method::GET, &callback, "").await;
    assert_eq!((status, body), (200, json!({"status": "ok"})));
    // Before the waiting login has taken the first one, and after.
    for taken in [false, true] {
        if taken {
            provider.asked().await;
        }
        let answer = server.open(Method::GET, &callback, "").await;
        assert_eq!(said(&answer), (404, "not_found", WAITS_FOR_NONE), "taken: {taken}");
        let paste = format!("{}/callback", started.path);
        let second = pasted(&started.state, "error=access_denied");
        let answer = server.keyed(Method::POST, &paste, &second).await;
        assert_eq!(said(&answer).1, "sign_in_not_pending", "taken: {taken}: {}", answer.1);
    }
    provider.release.add_permits(1);
    let ended = server.ended(&started.path).await;
    assert_eq!(ended["status"], "completed", "{ended}");
    let stored = server.stored();
    assert_eq!(stored.len(), 1, "the first answer is stored");
    let document: Value = serde_json::from_slice(&stored[0].1).unwrap();
    assert_eq!(document["access_token"], "fake-access-token");
}

#[tokio::test]
async fn an_answer_after_the_cancellation_stores_nothing() {
    let mut provider = Provider::new().await;
    let server = with_provider(&provider.base);
    let before = server.stored();
    let started = server.start("codex").await;
    let callback = format!("{CALLBACK}?state={}&code=c", started.state);
    assert_eq!(server.open(Method::GET, &callback, "").await.0, 200);
    provider.asked().await;
    let (_, body) = server.keyed(Method::DELETE, &started.path, "").await;
    assert_eq!(body["cancelled"], true);
    provider.release.add_permits(1);
    // Shutdown joins the login's worker, which has had its answer by then.
    server.state.shutdown().await;
    assert_eq!(server.stored(), before);
}

#[tokio::test]
async fn a_device_sign_in_answers_its_code_and_keeps_its_state() {
    let provider = Provider::new().await;
    let server = with_provider(&provider.base);
    let body = r#"{"provider":"kimi-ai"}"#;
    let (status, started) = server.keyed(Method::POST, START, body).await;
    assert_eq!(status, 202, "{started}");
    let id = started["id"].as_str().unwrap();
    assert_eq!(
        started,
        json!({"id": id, "provider": "kimi-ai", "flow": "device", "status": "pending",
            "url": "https://127.0.0.1:1/device", "user_code": "FAKE-CODE", "expires_in": 600})
    );
    let (_, now) = server.keyed(Method::GET, &format!("{START}/{id}"), "").await;
    assert_eq!(now, json!({"id": id, "provider": "kimi-ai", "status": "pending"}));
    let secret = server.state.oauth.state_of(id).unwrap();
    assert_eq!(secret.len(), 32, "128 random bits");
    assert!(!started.to_string().contains(&secret));
}

#[tokio::test]
async fn a_kimi_sign_in_rejects_the_domain_member() {
    let server = offline();
    for provider in ["kimi", "kimi-ai", "codex"] {
        let body = json!({"provider": provider, "domain": "kimi.ai"}).to_string();
        let answer = server.keyed(Method::POST, START, &body).await;
        assert_eq!(said(&answer), (400, "invalid_body", "invalid JSON request body"));
    }
}

/// Thirty callbacks a minute from an address, counted before anything in them is looked at.
#[tokio::test]
async fn callbacks_without_a_key_are_limited_by_address() {
    let server = offline();
    let started = server.start("codex").await;
    for _ in 0..30 {
        assert_eq!(server.open(Method::POST, CALLBACK, "[]").await.0, 400);
    }
    let callback = format!("{CALLBACK}?state={}&code=c", started.state);
    let answer = server.open(Method::GET, &callback, "").await;
    assert_eq!((said(&answer).0, said(&answer).1), (429, "rate_limited"));
    let (_, headers, _) = server.call(Method::GET, &callback, None).await;
    let seconds: u64 = headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=61).contains(&seconds), "{seconds}");
    let (_, now) = server.keyed(Method::GET, &started.path, "").await;
    assert_eq!(now["status"], "pending", "a refused callback changes nothing");
    let elsewhere = server.send("192.0.2.7", Method::GET, &callback, None, "").await;
    assert_eq!(elsewhere.0, 200, "another address is not held back: {}", elsewhere.1);
}

#[tokio::test]
async fn an_import_needs_a_service_account_file() {
    let server = offline();
    let before = server.stored();
    let answer = server.keyed(Method::POST, IMPORT, "{}").await;
    assert_eq!(said(&answer), (400, "invalid_body", "a form with a file is required"));
    let form = |file: &str| {
        format!("--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.json\"\r\n\r\n{file}\r\n--b--\r\n")
    };
    for (file, detail) in [
        ("not json", "the file is not valid JSON"),
        ("{}", "service account missing private_key"),
    ] {
        let request = Request::builder()
            .method(Method::POST)
            .uri(IMPORT)
            .header("host", "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
            .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))))
            .body(Body::from(form(file)))
            .unwrap();
        let response = server.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let answer = (status, serde_json::from_slice(&body).unwrap());
        assert_eq!(said(&answer), (400, "invalid_credential", detail));
    }
    assert_eq!(server.stored(), before);
}

#[tokio::test]
async fn the_callback_without_a_key_needs_management_and_a_small_body() {
    let unset = served("", "http://127.0.0.1:1/latest", true);
    for method in [Method::GET, Method::POST] {
        let answer = unset
            .open(
                method,
                &format!("{CALLBACK}?state=s&code=c"),
                r#"{"state":"s","code":"c"}"#,
            )
            .await;
        assert_eq!((said(&answer).0, said(&answer).1), (403, "forbidden"));
    }
    let server = offline();
    let body = |code: usize| json!({"state": "s", "code": "c".repeat(code)}).to_string();
    let most = 64 * 1024 - body(0).len();
    let answer = server.open(Method::POST, CALLBACK, &body(most)).await;
    assert_eq!(said(&answer).0, 404, "64 KiB");
    let answer = server.open(Method::POST, CALLBACK, &body(most + 1)).await;
    assert_eq!((said(&answer).0, said(&answer).1), (413, "body_too_large"));
}
