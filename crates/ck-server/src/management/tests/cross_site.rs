//! crates/AGENTS.md `management-cross-site`, through the served router: which hosts and web sites
//! reach management, and that a refused request counts no failure.
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::response::Response;
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use tower::ServiceExt as _;

use crate::management::api::{self as management, Management, Options};
use crate::store::config_store::ConfigStore;

const KEY: &str = "cross-site-management-key";
const CONFIG: &str = "/admin/v0/config/effective";
const SESSION: &str = "/admin/v0/session";
const LOCAL: &str = "127.0.0.1:8317";

type Headers<'a> = &'a [(&'a str, &'a str)];

struct Server {
    app: Router,
    peers: AtomicU32,
}

impl Server {
    fn new() -> Self {
        let store = Arc::new(ConfigStore::memory_with(
            "config-version: 8\n\
             server: {trusted-proxies: [10.9.0.0/16]}\n\
             access: {api-keys: [cross-site-client-key]}\n\
             management: {allowed-hosts: [panel.example, 'desk.example:3000', router.example, \
             'tls.example:443', 'plain.example:80', 'alt.example:8443']}\n",
        ));
        let executors = Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        };
        let rt = crate::testing::management_runtime(store.load().unwrap().config, vec![], executors);
        let options = Options {
            management_password: Some(KEY.into()),
            update_check_disabled: Some(true),
            login_base: Some("http://127.0.0.1:1".into()),
            ..Options::default()
        };
        let state = Management::with_options(rt.clone(), store, options);
        Self {
            app: crate::app(rt, management::router(state)),
            peers: AtomicU32::new(0),
        }
    }

    async fn send(&self, peer: SocketAddr, method: &str, path: &str, headers: Headers<'_>) -> (StatusCode, String) {
        self.send_body(peer, method, path, headers, "").await
    }

    async fn send_body(
        &self,
        peer: SocketAddr,
        method: &str,
        path: &str,
        headers: Headers<'_>,
        body: &'static str,
    ) -> (StatusCode, String) {
        let response = self.answer(peer, method, path, headers, body).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn answer(
        &self,
        peer: SocketAddr,
        method: &str,
        path: &str,
        headers: Headers<'_>,
        body: &'static str,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path).extension(ConnectInfo(peer));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body)).unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    /// The cookie of a new session and the secret that goes with it.
    async fn sign_in(&self, key: Headers<'_>) -> (String, String) {
        let response = self.answer(self.peer(false), "POST", SESSION, key, "").await;
        assert_eq!(response.status(), 200);
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        (cookie, body["dashboard_token"].as_str().unwrap().to_owned())
    }

    /// An address of its own for each request, so that no failure count carries over.
    fn peer(&self, proxy: bool) -> SocketAddr {
        let [.., high, low] = self.peers.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        SocketAddr::from(([10, if proxy { 9 } else { 8 }, high, low], 1))
    }
}

struct Case {
    name: &'static str,
    proxy: bool,
    host: &'static str,
    headers: Headers<'static>,
    /// The answers with the key, with the dashboard's cookie, and with neither.
    want: [u16; 3],
}

const PASS: [u16; 3] = [200, 200, 401];
const REFUSED: [u16; 3] = [403, 403, 403];
/// A session belongs to the dashboard's own origin: the list opens the key only.
const KEY_ONLY: [u16; 3] = [200, 403, 401];

const fn case(name: &'static str, host: &'static str, headers: Headers<'static>, want: [u16; 3]) -> Case {
    Case {
        name,
        proxy: false,
        host,
        headers,
        want,
    }
}

const fn proxied(name: &'static str, host: &'static str, headers: Headers<'static>, want: [u16; 3]) -> Case {
    Case {
        proxy: true,
        ..case(name, host, headers, want)
    }
}

const CROSS: (&str, &str) = ("sec-fetch-site", "cross-site");
const SAME: (&str, &str) = ("sec-fetch-site", "same-origin");

const SITES: &[Case] = &[
    case("no browser header", LOCAL, &[], PASS),
    case("same origin", LOCAL, &[SAME, ("origin", "http://127.0.0.1:8317")], PASS),
    case(
        "same origin over plain HTTP",
        LOCAL,
        &[("origin", "http://127.0.0.1:8317")],
        PASS,
    ),
    case("typed address", LOCAL, &[("sec-fetch-site", "none")], KEY_ONLY),
    case(
        "other site",
        LOCAL,
        &[CROSS, ("origin", "http://evil.example")],
        REFUSED,
    ),
    case("other site's image", LOCAL, &[CROSS], REFUSED),
    case(
        "other site over plain HTTP",
        LOCAL,
        &[("origin", "http://evil.example")],
        REFUSED,
    ),
    case("opaque origin", LOCAL, &[("origin", "null")], REFUSED),
    case(
        "sibling port",
        LOCAL,
        &[("sec-fetch-site", "same-site"), ("origin", "http://127.0.0.1:3000")],
        REFUSED,
    ),
    case(
        "listed site",
        LOCAL,
        &[CROSS, ("origin", "https://panel.example")],
        KEY_ONLY,
    ),
    case(
        "listed site, other case and port",
        LOCAL,
        &[("origin", "https://Panel.Example:444")],
        KEY_ONLY,
    ),
    case(
        "listed site with its port",
        LOCAL,
        &[CROSS, ("origin", "http://desk.example:3000")],
        KEY_ONLY,
    ),
    case(
        "listed site with another port",
        LOCAL,
        &[CROSS, ("origin", "http://desk.example:3001")],
        REFUSED,
    ),
    case(
        "listed default HTTPS port",
        LOCAL,
        &[CROSS, ("origin", "https://tls.example")],
        KEY_ONLY,
    ),
    case(
        "listed default HTTP port",
        LOCAL,
        &[CROSS, ("origin", "http://plain.example")],
        KEY_ONLY,
    ),
    case(
        "HTTPS port over HTTP",
        LOCAL,
        &[CROSS, ("origin", "http://tls.example")],
        REFUSED,
    ),
    case(
        "HTTP port over HTTPS",
        LOCAL,
        &[CROSS, ("origin", "https://plain.example")],
        REFUSED,
    ),
    case(
        "listed port is not the default one",
        LOCAL,
        &[CROSS, ("origin", "https://alt.example")],
        REFUSED,
    ),
    case(
        "listed name inside another",
        LOCAL,
        &[CROSS, ("origin", "http://panel.example.evil.example")],
        REFUSED,
    ),
];

const HOSTS: &[Case] = &[
    case("localhost", "LocalHost:9000", &[], PASS),
    case("IPv4 without a port", "192.168.1.5", &[], PASS),
    case("IPv6", "[::1]:8317", &[SAME, ("origin", "http://[::1]:8317")], PASS),
    case("IPv6 without a port", "[fd00::5]", &[], PASS),
    case("unlisted name", "rebind.example:8317", &[], REFUSED),
    case(
        "unlisted name, same origin",
        "rebind.example:8317",
        &[SAME, ("origin", "http://rebind.example:8317")],
        REFUSED,
    ),
    case("name that starts as an address", "127.0.0.1.evil.example", &[], REFUSED),
    case(
        "name that starts as localhost",
        "localhost.evil.example:8317",
        &[],
        REFUSED,
    ),
    case(
        "listed name",
        "router.example:8317",
        &[SAME, ("origin", "http://router.example:8317")],
        PASS,
    ),
    case("listed name with another port", "desk.example:8317", &[], REFUSED),
    case("HTTPS port left out of Host", "tls.example", &[], PASS),
    case("HTTP port left out of Host", "plain.example", &[], PASS),
    case("another port left out of Host", "alt.example", &[], REFUSED),
    case(
        "untrusted peer's forwarded name",
        LOCAL,
        &[("x-forwarded-host", "evil.example")],
        PASS,
    ),
    case(
        "unlisted name behind an untrusted peer",
        "evil.example",
        &[("x-forwarded-host", "localhost")],
        REFUSED,
    ),
    proxied(
        "trusted proxy, listed name",
        LOCAL,
        &[
            ("x-forwarded-host", "router.example"),
            ("origin", "https://router.example"),
        ],
        PASS,
    ),
    proxied(
        "trusted proxy, unlisted name",
        LOCAL,
        &[("x-forwarded-host", "evil.example")],
        REFUSED,
    ),
    proxied(
        "page on a trusted proxy's machine",
        "rebind.example:8317",
        &[("x-forwarded-host", "localhost")],
        REFUSED,
    ),
];

#[tokio::test]
async fn only_listed_sites_and_names_reach_a_key_or_session_check() {
    let server = Server::new();
    let bearer = format!("Bearer {KEY}");
    let key: Headers = &[("authorization", &bearer)];
    let (cookie, token) = server.sign_in(key).await;
    let session: Headers = &[("cookie", &cookie), ("x-ck-dashboard", &token)];
    let stale: Headers = &[("cookie", "cooker_session=stale"), ("x-ck-dashboard", "1")];
    for case in SITES.iter().chain(HOSTS) {
        let name = case.name;
        let host = [("host", case.host)];
        let sent = |credential| [&host, case.headers, credential].concat();
        for (credential, want) in [key, session, &[]].into_iter().zip(case.want) {
            let headers = sent(credential);
            let (status, body) = server.send(server.peer(case.proxy), "GET", CONFIG, &headers).await;
            assert_eq!(status, want, "{name}, {credential:?}: {body}");
            if want == 403 && credential != session {
                assert!(body.contains("management.allowed-hosts"), "{name}: {body}");
                assert!(!body.contains(".example"), "{name} repeats the host: {body}");
            }
        }
        // Signing in, resuming and signing out follow the cookie's rule: the dashboard's own
        // origin only. An accepted sign-out names no live session; a refused one names it, and
        // the later cases show that it survived.
        let same = case.want[1] == 200;
        let leaving = if same { stale } else { session };
        for (method, credential, accepted) in [("POST", key, 200), ("GET", session, 204), ("DELETE", leaving, 204)] {
            let headers = sent(credential);
            let response = server
                .answer(server.peer(case.proxy), method, SESSION, &headers, "")
                .await;
            let want = if same { accepted } else { 403 };
            assert_eq!(response.status(), want, "{name}, {method} session");
        }
    }
    // Sign-out refuses a name as the guard does, and ends nothing.
    let rebound: Headers = &[("host", "rebind.example:8317"), session[0], session[1]];
    let (status, body) = server.send(server.peer(false), "DELETE", SESSION, rebound).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("management.allowed-hosts"), "{body}");
    let local: Headers = &[("host", LOCAL), session[0], session[1]];
    let (status, body) = server.send(server.peer(false), "GET", SESSION, local).await;
    assert_eq!(status, 204, "{body}");
}

#[tokio::test]
async fn refused_requests_never_ban_loopback() {
    let server = Server::new();
    let local = SocketAddr::from(([127, 0, 0, 1], 40000));
    let bearer = format!("Bearer {KEY}");
    let (host, wrong) = (("host", LOCAL), ("authorization", "Bearer wrong"));
    let evil = ("origin", "http://evil.example");
    let rebound = ("host", "rebind.example:8317");
    let refused: [Headers; 5] = [
        &[host, wrong, evil],
        &[host, wrong, CROSS],
        &[host, CROSS],
        &[rebound, wrong],
        &[rebound],
    ];
    for headers in refused {
        for (method, path) in [("GET", CONFIG), ("POST", SESSION)] {
            for _ in 0..20 {
                let (status, body) = server.send(local, method, path, headers).await;
                assert_eq!(status, 403, "{body}");
                assert!(!body.contains("banned"), "{method} {path} {headers:?}: {body}");
            }
        }
        let (status, body) = server
            .send(local, "GET", CONFIG, &[host, ("authorization", &bearer)])
            .await;
        assert_eq!(status, 200, "{headers:?}: {body}");
    }
    // A listed site's wrong key counts like any other: the list grants no unlimited guesses.
    let listed = ("origin", "https://panel.example");
    for headers in [&[host, wrong, listed] as Headers, &[host, wrong]] {
        let server = Server::new();
        for _ in 0..5 {
            assert_eq!(server.send(local, "GET", CONFIG, headers).await.0, 401, "{headers:?}");
        }
        let (status, body) = server
            .send(local, "GET", CONFIG, &[host, ("authorization", &bearer)])
            .await;
        assert_eq!(status, 403);
        assert!(body.contains("banned"), "{body}");
    }
}

/// A provider sends the browser back by a cross-site navigation, to whatever name the
/// dashboard was opened under, and links to the dashboard come from anywhere.
#[tokio::test]
async fn sign_in_callbacks_and_the_dashboard_stay_open_to_other_sites() {
    let server = Server::new();
    let query = "?code=c&state=unknown";
    for path in [
        "/callback",
        "/devin/callback",
        "/codex/callback",
        "/anthropic/callback",
        "/antigravity/callback",
        "/management.html",
    ] {
        let uri = format!("{path}{query}");
        let direct = server.send(server.peer(false), "GET", &uri, &[("host", LOCAL)]).await;
        let cross = [("host", "rebind.example:8317"), CROSS, ("sec-fetch-mode", "navigate")];
        let returned = server.send(server.peer(false), "GET", &uri, &cross).await;
        assert_eq!(returned, direct, "{path}");
        assert_ne!(direct.0, 403, "{path}: {}", direct.1);
    }
    let callback = "/admin/v0/sign-ins/callback";
    let cross = [("host", "rebind.example:8317"), CROSS, ("sec-fetch-mode", "navigate")];
    for method in ["GET", "POST"] {
        let uri = format!("{callback}{query}");
        let direct = server.send(server.peer(false), method, &uri, &[("host", LOCAL)]).await;
        let returned = server.send(server.peer(false), method, &uri, &cross).await;
        assert_eq!(returned.0, direct.0, "{method}: {}", returned.1);
        assert_ne!(direct.0, 403, "{method}: {}", direct.1);
    }
    // A state that a started login registered: only its handler answers 200.
    let bearer = format!("Bearer {KEY}");
    let json = [
        ("host", LOCAL),
        ("authorization", bearer.as_str()),
        ("content-type", "application/json"),
    ];
    let (status, body) = server
        .send_body(
            server.peer(false),
            "POST",
            "/admin/v0/sign-ins",
            &json,
            r#"{"provider":"codex"}"#,
        )
        .await;
    assert_eq!(status, 202, "{body}");
    let login: serde_json::Value = serde_json::from_str(&body).unwrap();
    let address = url::Url::parse(login["url"].as_str().unwrap()).unwrap();
    let state = address.query_pairs().find(|(name, _)| name == "state").unwrap().1;
    let uri = format!("{callback}?error=access_denied&state={state}");
    let (status, body) = server.send(server.peer(false), "GET", &uri, &cross).await;
    assert_eq!(status, 200, "{body}");
}
