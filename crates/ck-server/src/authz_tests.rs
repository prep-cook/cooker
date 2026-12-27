//! crates/AGENTS.md `authz`: every route refuses a request without a credential, or is marked
//! [`public`] with the reason where it is defined.
//!
//! The routes come from the served router itself, so a new one is covered without an edit here.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::Location;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::{get, post, put};
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use tower::ServiceExt as _;
use tower::util::MapResponseLayer;

use super::{WRONG_METHOD, app, router};
use crate::Runtime;
use crate::management::api::{self as management, Management, Options};
use crate::net::access::require_client_key;
use crate::store::config_store::ConfigStore;

thread_local! {
    /// Where [`public`] marked a route on this thread, whether or not a request can reach it.
    /// A mark's index here is its identity: two routes can share a source line.
    static MARKS: RefCell<Vec<&'static Location<'static>>> = const { RefCell::new(Vec::new()) };
}

/// Carried by the responses of a route marked [`public`].
#[derive(Clone, Copy)]
struct Public {
    id: usize,
    reason: &'static str,
    at: &'static Location<'static>,
}

/// [`super::public`] in tests: it adds the mark to the route's responses.
#[track_caller]
pub(crate) fn public(reason: &'static str) -> MapResponseLayer<impl FnOnce(Response) -> Response + Clone> {
    let at = Location::caller();
    let id = MARKS.with_borrow_mut(|marks| {
        marks.push(at);
        marks.len() - 1
    });
    let mark = Public { id, reason, at };
    MapResponseLayer::new(move |mut res: Response| {
        res.extensions_mut().insert(mark);
        res
    })
}

/// The methods axum routes, as its `MethodRouter` names them.
const METHODS: [&str; 9] = [
    "get", "head", "delete", "options", "patch", "post", "put", "trace", "connect",
];

/// The guards' answers to a request with no credential at all. The text tells them from a ban,
/// the remote policy, an unset key and a handler's own 401.
const NO_CLIENT_KEY: &str = "Missing API key";
const NO_MANAGEMENT_KEY: &str = "missing management key";
/// The session check and the end of an enrolment have a credential of their own, the dashboard's
/// cookie, and this answer.
const SESSION: [&str; 2] = ["/admin/v0/session", "/admin/v0/passkeys/register/finish"];
const NO_SESSION: &str = "invalid or expired session";

/// The value of every path parameter. No route has it as a literal segment, which would take
/// the request from the parameterized route.
const PARAMETER: &str = "authz-parameter";

struct Route {
    path: String,
    /// The methods with a handler of their own.
    methods: Vec<&'static str>,
    refusal: &'static str,
}

/// The routes registered on `router`, from its `Debug` text: axum has no other view of them. A
/// fallback service is opaque there, so each router is read before it becomes one.
fn table(router: &Router, refusal: &'static str) -> Vec<Route> {
    const CHANGED: &str = "axum's Debug text of a Router changed: adapt `table`";
    let text = format!("{router:?}");
    let own = text
        .strip_prefix("Router { path_router: PathRouter { routes: {")
        .and_then(|rest| rest.split_once("}, fallback_router: "))
        .expect(CHANGED)
        .0;
    let (endpoints, paths) = own.split_once("}, node: Node { paths: {").expect(CHANGED);
    let entries = |map: &str| -> BTreeMap<String, String> {
        let entries = map.split("RouteId(").skip(1);
        entries
            .map(|entry| {
                let (id, value) = entry.split_once("): ").expect(CHANGED);
                (id.to_owned(), value.to_owned())
            })
            .collect()
    };
    let (endpoints, paths) = (entries(endpoints), entries(paths));
    assert!(endpoints.keys().eq(paths.keys()), "{CHANGED}");
    let registered = |endpoint: &str, method: &str| {
        // A whole service on the path takes every method.
        if endpoint.starts_with("Route(") {
            return true;
        }
        let (_, handler) = endpoint.split_once(&format!(" {method}: ")).expect(CHANGED);
        let present = handler.starts_with("Route") || handler.starts_with("BoxedHandler");
        assert!(present || handler.starts_with("None"), "{CHANGED}");
        present
    };
    paths
        .iter()
        .map(|(id, path)| Route {
            path: path.split('"').nth(1).expect(CHANGED).to_owned(),
            methods: METHODS.into_iter().filter(|m| registered(&endpoints[id], m)).collect(),
            refusal,
        })
        .collect()
}

/// A path `template` matches.
fn example(template: &str) -> String {
    let segments = template.split('/');
    let path: Vec<&str> = segments
        .map(|s| if s.starts_with('{') { PARAMETER } else { s })
        .collect();
    let path = path.join("/");
    assert!(!path.contains('{'), "{template}: a parameter inside a segment");
    path
}

/// A request with no credential, with the header the dashboard's session check asks for. Each comes from its own address: the fifth management request
/// without a key from one address bans it. A GET asks for a WebSocket, so that no upgrade
/// extractor refuses it ahead of the guard.
fn request(method: &str, path: &str, peer: u32) -> Request {
    let mut request = Request::builder()
        .method(method.to_ascii_uppercase().as_str())
        .uri(path)
        .header("host", "localhost")
        .header("x-ck-dashboard", "1")
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::from(0x0a00_0000 + peer), 1))));
    if method == "get" {
        request = request
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
    }
    request.body(Body::empty()).unwrap()
}

/// Asks `app` for every route with every method and no credential, and returns what is wrong:
/// an answer that is neither a guard's refusal nor marked public, one that is both, and a mark
/// that no answer carries.
async fn audit(app: &Router, routes: &[Route]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut unseen: BTreeMap<_, _> = MARKS.take().into_iter().enumerate().collect();
    let requests = routes.iter().flat_map(|route| METHODS.map(|method| (route, method)));
    for (peer, (route, method)) in (1..).zip(requests) {
        let name = format!("{} {}", method.to_ascii_uppercase(), route.path);
        let request = request(method, &example(&route.path), peer);
        let response = app.clone().oneshot(request).await.unwrap();
        let (mark, status) = (response.extensions().get::<Public>().copied(), response.status());
        // Only a refusal and a missing route are read: another body may never end.
        let body = match status {
            StatusCode::UNAUTHORIZED
            | StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NO_CONTENT => axum::body::to_bytes(response.into_body(), 1 << 16).await.unwrap(),
            _ => "unread".into(),
        };
        // The answer to a HEAD has no text to compare.
        let text = String::from_utf8_lossy(&body);
        let refused = status == StatusCode::UNAUTHORIZED
            && (method == "head"
                || text.contains(route.refusal)
                || SESSION.contains(&route.path.as_str()) && text.contains(NO_SESSION));
        // No handler: a bare 404 or 405, the API's 405, `/admin`'s `unknown_route` error, or the CORS
        // layer's answer to every OPTIONS. HEAD is registered on management paths only to
        // give that 404.
        let admin = crate::observability::api::is_admin_path(&route.path);
        let unknown = admin && text.contains(r#""code":"unknown_route""#);
        let absent = (method == "head" || !route.methods.contains(&method))
            && (body.is_empty() || unknown || text.contains(WRONG_METHOD))
            && match status {
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => true,
                StatusCode::NO_CONTENT => method == "options",
                _ => false,
            };
        match mark {
            Some(mark) => {
                unseen.remove(&mark.id);
                if refused {
                    problems.push(format!("{name}: marked public at {}, but a guard refuses it", mark.at));
                } else if mark.reason.is_empty() {
                    problems.push(format!("{name}: marked public at {} without a reason", mark.at));
                }
            }
            None if refused || absent => {}
            None => problems.push(format!("{name}: no authorization check and no `public` mark")),
        }
    }
    problems.extend(
        unseen
            .values()
            .map(|at| format!("{at}: marked public, but no route shows it")),
    );
    problems
}

/// A runtime and management state whose guards all ask for a key: client keys, a relay key and
/// a management secret are set, and remote peers may call.
pub(super) fn states() -> (Arc<Runtime>, Arc<Management>) {
    let store = Arc::new(ConfigStore::memory_with(
        "config-version: 8\n\
         access: {api-keys: [authz-client-key]}\n\
         management: {secret-key: authz-management-key, allow-remote: true}\n\
         oauth: {providers: {aistudio: {relay-keys: [authz-relay-key]}}}\n",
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
        management_password: Some(String::new()),
        update_check_disabled: Some(true),
        login_base: Some("http://127.0.0.1:1".into()),
        ..Options::default()
    };
    let state = Management::with_options(rt.clone(), store, options);
    (rt, state)
}

/// The routes of `app` and `management`, plus a path of each kind that has none.
fn routes(app: &Router, management: &Router) -> Vec<Route> {
    let mut routes = table(app, NO_CLIENT_KEY);
    routes.extend(table(management, NO_MANAGEMENT_KEY));
    let taken = |route: &Route| route.path.split('/').any(|segment| segment == PARAMETER);
    assert!(!routes.iter().any(taken), "a route has the literal segment {PARAMETER}");
    for (path, refusal) in [
        ("/authz-unregistered", NO_CLIENT_KEY),
        ("/admin/v0/authz-unregistered", NO_MANAGEMENT_KEY),
    ] {
        routes.push(Route {
            path: path.into(),
            methods: vec![],
            refusal,
        });
    }
    routes
}

#[tokio::test]
async fn every_route_checks_authorization_or_is_marked_public() {
    let (rt, state) = states();
    let management = management::router(state);
    let app = app(rt, management.clone());
    let routes = routes(&app, &management);
    for (method, path) in [
        ("get", "/healthz"),
        ("post", "/v1/chat/completions"),
        ("post", "/v1/alpha/search"),
        ("get", "/v1/key/usage"),
        ("get", "/v1/ws"),
        ("get", "/v1/realtime"),
        ("post", "/v1/realtime/client_secrets"),
        ("put", "/admin/v0/config/resources/{kind}/{id}"),
        ("get", "/admin/v0/server/latest-version"),
        ("delete", "/admin/v0/session"),
        ("post", "/admin/v0/credentials/{id}/quota/fetch"),
        ("post", "/admin/v0/probes"),
        ("get", "/admin/v0/credentials"),
        ("get", "/management.html"),
    ] {
        let known = |route: &Route| route.path == path && route.methods.contains(&method);
        assert!(
            routes.iter().any(known),
            "{method} {path} is not in the table that was read"
        );
    }
    let problems = audit(&app, &routes).await;
    assert!(
        problems.is_empty(),
        "guard these routes, or mark them `public` with a reason:\n{}",
        problems.join("\n")
    );
}

/// The routes of `router` at `/admin` and under `/admin/v0`, `HEAD` included. A route of
/// `any` names no method: it is one entry, `any`.
fn admin_v0(router: &Router) -> BTreeSet<String> {
    table(router, NO_MANAGEMENT_KEY)
        .iter()
        .filter(|route| route.path == "/admin" || route.path.starts_with("/admin/v0"))
        .flat_map(|route| {
            let any = route.methods.is_empty().then_some("any");
            let methods = route.methods.iter().copied().chain(any);
            methods.map(move |method| format!("{method} {}", route.path))
        })
        .collect()
}

#[test]
fn a_planted_admin_v0_route_is_seen_whatever_its_methods() {
    let planted = Router::new()
        .route("/admin/v0/any", axum::routing::any(|| async {}))
        .route("/admin/v0/head", axum::routing::head(|| async {}));
    let seen = ["any /admin/v0/any", "head /admin/v0/head"].map(str::to_owned);
    assert_eq!(admin_v0(&planted), BTreeSet::from(seen));
}

/// What is served at `/admin` and under `/admin/v0` is what the document lists: no route is
/// added beside the declarations in v0.rs, neither in the application's router nor in the management one.
#[tokio::test]
async fn every_admin_v0_route_is_described() {
    let (rt, state) = states();
    assert_eq!(admin_v0(&app(rt, Router::new())), BTreeSet::new());
    let document: serde_json::Value = serde_json::from_str(&management::v0::document()).unwrap();
    let mut described = BTreeSet::new();
    for (path, item) in document["paths"].as_object().unwrap() {
        // v0.rs registers `HEAD` on each of its paths only to answer `unknown_route`.
        described.insert(format!("head {path}"));
        described.extend(
            item.as_object()
                .unwrap()
                .keys()
                .map(|method| format!("{method} {path}")),
        );
    }
    assert_eq!(admin_v0(&management::router(state)), described);
}

/// [`audit`] over the served router with one more route on `served` or on `management`.
async fn audit_planted(
    plant: impl FnOnce(&Arc<Runtime>, Router) -> Router,
    plant_management: impl FnOnce(Router) -> Router,
) -> Vec<String> {
    let (rt, state) = states();
    let management = plant_management(management::router(state));
    let app = plant(&rt, app(rt.clone(), management.clone()));
    audit(&app, &routes(&app, &management)).await
}

/// `HEAD` runs no handler that delivers a sign-in's code, polls an upstream or upgrades, and the
/// refusal names the methods the route has.
#[tokio::test]
async fn head_is_refused_outside_the_listed_reads() {
    const HEAD_ROUTES: [&str; 8] = [
        "/",
        "/healthz",
        "/v1/key/usage",
        "/v1/models",
        "/v1/models/",
        "/v1/models/{*model}",
        "/v1beta/models",
        "/v1beta/models/{*action}",
    ];
    let (rt, _state) = states();
    let api = router(rt);
    let table = table(&api, NO_CLIENT_KEY);
    for route in table.iter().filter(|route| route.methods.contains(&"get")) {
        let head = request("head", &example(&route.path), 1);
        let response = api.clone().oneshot(head).await.unwrap();
        let refused = response.status() == StatusCode::METHOD_NOT_ALLOWED;
        assert_ne!(refused, HEAD_ROUTES.contains(&route.path.as_str()), "{}", route.path);
        if refused {
            let methods = route.methods.join(",").to_ascii_uppercase();
            assert_eq!(response.headers()["allow"], methods.as_str(), "{}", route.path);
            let put = request("put", &example(&route.path), 1);
            let response = api.clone().oneshot(put).await.unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{}", route.path);
            assert_eq!(response.headers()["allow"], methods.as_str(), "{}", route.path);
        }
    }
    for path in HEAD_ROUTES {
        assert!(table.iter().any(|route| route.path == path), "{path} is no route");
    }
}

async fn planted() -> &'static str {
    "planted"
}

#[tokio::test]
async fn an_unguarded_route_is_reported() {
    let problems = audit_planted(|_, app| app.route("/v1/planted", post(planted)), |m| m).await;
    assert_eq!(
        problems,
        ["POST /v1/planted: no authorization check and no `public` mark"]
    );
}

#[tokio::test]
async fn an_unguarded_method_on_a_guarded_path_is_reported() {
    let problems = audit_planted(|_, app| app, |m| m.route("/admin/v0/config/export", put(planted))).await;
    assert_eq!(
        problems,
        ["PUT /admin/v0/config/export: no authorization check and no `public` mark"]
    );
}

#[tokio::test]
async fn a_public_mark_on_a_guarded_route_is_reported() {
    let guard = |rt: &Arc<Runtime>| from_fn_with_state(rt.clone(), require_client_key);
    let inside = audit_planted(
        |rt, app| {
            let route = post(planted).route_layer(public("planted")).route_layer(guard(rt));
            app.route("/v1/planted", route)
        },
        |m| m,
    )
    .await;
    assert_eq!(inside.len(), 1, "{inside:?}");
    assert!(
        inside[0].ends_with("marked public, but no route shows it"),
        "{inside:?}"
    );
    let outside = audit_planted(
        |rt, app| {
            let route = post(planted).route_layer(guard(rt)).route_layer(public("planted"));
            app.route("/v1/planted", route)
        },
        |m| m,
    )
    .await;
    assert_eq!(outside.len(), 1, "{outside:?}");
    assert!(outside[0].starts_with("POST /v1/planted: marked public"), "{outside:?}");
}

#[tokio::test]
async fn a_literal_route_does_not_hide_its_parameterized_neighbour() {
    let problems = audit_planted(
        |rt, app| {
            let guarded = get(planted).route_layer(from_fn_with_state(rt.clone(), require_client_key));
            app.route("/v1/planted/x", guarded)
                .route("/v1/planted/{id}", get(planted))
        },
        |m| m,
    )
    .await;
    assert_eq!(
        problems,
        [
            "GET /v1/planted/{id}: no authorization check and no `public` mark",
            "HEAD /v1/planted/{id}: no authorization check and no `public` mark"
        ]
    );
}

#[tokio::test]
async fn a_stale_mark_is_reported_though_another_shares_its_line() {
    let problems = audit_planted(
        |rt, app| {
            let marked = || post(planted).route_layer(public("planted"));
            let guard = from_fn_with_state(rt.clone(), require_client_key);
            app.route("/v1/planted/open", marked())
                .route("/v1/planted/shut", marked().route_layer(guard))
        },
        |m| m,
    )
    .await;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].ends_with("marked public, but no route shows it"),
        "{problems:?}"
    );
}
