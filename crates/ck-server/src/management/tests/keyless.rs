//! While no client key is configured, a page of another web site gets nothing from the client
//! API; with one, the key decides alone. The served router is layered as the binary layers it.
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, StatusCode};
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use tower::ServiceExt as _;

use crate::Runtime;
use crate::management::api::{self as management, Management, Options};
use crate::store::config_store::ConfigStore;

const KEYLESS: &str = "config-version: 8\n\
    server: {trusted-proxies: [10.9.0.0/16]}\n\
    management: {allowed-hosts: [router.example, panel.example]}\n";
const KEYED: &str = "config-version: 8\n\
    server: {trusted-proxies: [10.9.0.0/16]}\n\
    management: {allowed-hosts: [router.example, panel.example]}\n\
    access: {api-keys: [fake-client-key]}\n";
const BEARER: (&str, &str) = ("authorization", "Bearer fake-client-key");

const LOCAL: (&str, &str) = ("host", "127.0.0.1:8317");
const REBOUND: (&str, &str) = ("host", "rebind.example:8317");
const CROSS: (&str, &str) = ("sec-fetch-site", "cross-site");
const SAME: (&str, &str) = ("sec-fetch-site", "same-origin");
const EVIL: (&str, &str) = ("origin", "http://evil.example");
const OWN: (&str, &str) = ("origin", "http://127.0.0.1:8317");

type Headers<'a> = &'a [(&'a str, &'a str)];

/// Requests a web page made, which only a client key lets through.
const REFUSED: [Headers<'static>; 11] = [
    &[LOCAL, CROSS],
    &[LOCAL, CROSS, OWN],
    &[LOCAL, ("sec-fetch-site", "same-site")],
    &[LOCAL, EVIL],
    &[LOCAL, ("origin", "null")],
    &[LOCAL, ("origin", "http://127.0.0.1:3000")],
    // The management list names no web sites for the client API.
    &[LOCAL, CROSS, ("origin", "https://panel.example")],
    &[REBOUND],
    &[REBOUND, SAME, ("origin", "http://rebind.example:8317")],
    &[("host", "localhost.evil.example")],
    &[LOCAL, ("origin", "https://router.example")],
];

/// Requests of a program, of the server's own pages and to its names.
const ADMITTED: [Headers<'static>; 8] = [
    &[LOCAL],
    &[LOCAL, SAME, OWN],
    &[LOCAL, OWN],
    &[LOCAL, ("sec-fetch-site", "none")],
    // A proxy that rewrites `Host`: the browser's own verdict decides.
    &[LOCAL, SAME, ("origin", "https://router.example")],
    &[("host", "localhost:9000")],
    &[("host", "[::1]:8317"), ("origin", "http://[::1]:8317")],
    &[
        ("host", "router.example:8317"),
        ("origin", "http://router.example:8317"),
    ],
];

struct Server {
    rt: Arc<Runtime>,
    app: Router,
}

impl Server {
    fn new(config: &str) -> Self {
        let store = Arc::new(ConfigStore::memory_with(config));
        let executors = Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        };
        let rt = crate::testing::management_runtime(store.load().unwrap().config, vec![], executors);
        let options = Options {
            update_check_disabled: Some(true),
            ..Options::default()
        };
        let state = Management::with_options(rt.clone(), store, options);
        let app = crate::app(rt.clone(), management::router(state));
        let app = app.layer(axum::middleware::from_fn(management::cors));
        let app = management::keyless_guard(&rt, app);
        Self { rt, app }
    }

    fn publish(&self, text: &str) {
        let mut config = ck_config::Config::parse(text).unwrap();
        config.auth_dir = self.rt.config().auth_dir.clone();
        let reconcile = |config, rules| self.rt.store.install_config(config, rules);
        assert!(self.rt.install_service_configuration(config, Some(reconcile)));
    }

    async fn send_from(&self, peer: [u8; 4], method: &str, path: &str, headers: Headers<'_>) -> Answer {
        let peer = ConnectInfo(SocketAddr::from((peer, 40000)));
        let mut request = Request::builder().method(method).uri(path).extension(peer);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        Answer {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    async fn send(&self, method: &str, path: &str, headers: Headers<'_>) -> Answer {
        self.send_from([127, 0, 0, 1], method, path, headers).await
    }
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn cors(&self) -> bool {
        self.headers
            .keys()
            .any(|name| name.as_str().starts_with("access-control-"))
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

/// An upgrade request with `headers` beside the handshake's own.
fn upgrade<'a>(headers: Headers<'a>) -> Vec<(&'a str, &'a str)> {
    let handshake = [
        ("connection", "Upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ];
    [headers, &handshake].concat()
}

#[tokio::test]
async fn without_a_key_only_programs_and_own_pages_reach_the_client_api() {
    let server = Server::new(KEYLESS);
    for headers in REFUSED {
        let answer = server.send("GET", "/v1/models", headers).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{headers:?}: {}", answer.body);
        assert!(!answer.cors(), "{headers:?}: {:?}", answer.headers);
        assert!(answer.body.contains("client key"), "{headers:?}: {}", answer.body);
        assert!(!answer.body.contains(".example"), "{headers:?}: {}", answer.body);
    }
    for headers in ADMITTED {
        let answer = server.send("GET", "/v1/models", headers).await;
        assert_eq!(answer.status, StatusCode::OK, "{headers:?}: {}", answer.body);
    }
}

#[tokio::test]
async fn a_trusted_proxys_forwarded_name_counts() {
    // Without a written `host` a proxy on another computer is refused before its headers are read.
    let server = Server::new(&KEYLESS.replace("server: {", "server: {host: 0.0.0.0, "));
    for (name, origin, status) in [
        ("router.example", "https://router.example", StatusCode::OK),
        ("evil.example", "https://evil.example", StatusCode::FORBIDDEN),
    ] {
        let headers = [LOCAL, ("x-forwarded-host", name), ("origin", origin)];
        let answer = server.send_from([10, 9, 0, 1], "GET", "/v1/models", &headers).await;
        assert_eq!(answer.status, status, "{name}: {}", answer.body);
    }
}

#[tokio::test]
async fn a_refusal_has_the_protocols_error_form() {
    let server = Server::new(KEYLESS);
    let headers: Headers = &[LOCAL, CROSS];
    let openai = server.send("POST", "/v1/chat/completions", headers).await;
    assert_eq!(openai.json()["error"]["type"], "permission_error", "{}", openai.body);
    let claude = server.send("POST", "/v1/messages", headers).await;
    assert_eq!(claude.json()["type"], "error", "{}", claude.body);
    let gemini = server.send("GET", "/v1beta/models", headers).await;
    assert_eq!(gemini.json()["error"]["code"], 403, "{}", gemini.body);
    for answer in [openai, claude, gemini] {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    }
}

#[tokio::test]
async fn without_a_key_a_foreign_preflight_and_upgrade_are_refused() {
    let server = Server::new(KEYLESS);
    for headers in [&[LOCAL, CROSS, EVIL] as Headers, &[LOCAL, EVIL], &[REBOUND]] {
        let answer = server.send("OPTIONS", "/v1/chat/completions", headers).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{headers:?}: {}", answer.body);
        assert!(!answer.cors(), "{headers:?}: {:?}", answer.headers);
    }
    let own = server.send("OPTIONS", "/v1/chat/completions", &[LOCAL, OWN]).await;
    assert_eq!((own.status, own.cors()), (StatusCode::NO_CONTENT, true));
    for path in ["/v1/responses", "/backend-api/codex/responses", "/v1/realtime"] {
        for headers in [&[LOCAL, EVIL] as Headers, &[LOCAL, CROSS], &[REBOUND]] {
            let answer = server.send("GET", path, &upgrade(headers)).await;
            assert_eq!(
                answer.status,
                StatusCode::FORBIDDEN,
                "{path} {headers:?}: {}",
                answer.body
            );
        }
        let own = server.send("GET", path, &upgrade(&[LOCAL, OWN])).await;
        assert_ne!(own.status, StatusCode::FORBIDDEN, "{path}: {}", own.body);
    }
}

#[tokio::test]
async fn health_static_files_and_sign_in_callbacks_are_unaffected() {
    let server = Server::new(KEYLESS);
    for path in ["/healthz", "/", "/management.html", "/codex/callback?state=s"] {
        let direct = server.send("GET", path, &[LOCAL]).await;
        let foreign = server.send("GET", path, &[REBOUND, CROSS, EVIL]).await;
        assert_eq!(foreign.status, direct.status, "{path}: {}", foreign.body);
        assert_ne!(direct.status, StatusCode::FORBIDDEN, "{path}: {}", direct.body);
    }
}

/// With a key, every request a page can make is answered as before: by the key alone.
async fn assert_the_key_decides(server: &Server) {
    for headers in REFUSED.into_iter().chain(ADMITTED) {
        let keyed = [headers, &[BEARER]].concat();
        let answer = server.send("GET", "/v1/models", &keyed).await;
        assert_eq!(answer.status, StatusCode::OK, "{headers:?}: {}", answer.body);
        assert!(answer.cors(), "{headers:?}");
        let answer = server.send("GET", "/v1/models", headers).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{headers:?}: {}", answer.body);
        assert!(answer.cors(), "{headers:?}");
        let preflight = server.send("OPTIONS", "/v1/models", headers).await;
        assert_eq!((preflight.status, preflight.cors()), (StatusCode::NO_CONTENT, true));
    }
}

#[tokio::test]
async fn a_key_added_or_removed_while_running_applies_at_once() {
    let server = Server::new(KEYED);
    assert_the_key_decides(&server).await;
    server.publish(KEYLESS);
    let refused = server.send("GET", "/v1/models", &[LOCAL, CROSS, BEARER]).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    server.publish(KEYED);
    assert_the_key_decides(&server).await;
}
