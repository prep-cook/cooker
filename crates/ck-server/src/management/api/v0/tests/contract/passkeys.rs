//! The cases of the passkeys. The harness calls `localhost` over plain HTTP, which is an origin
//! that browsers accept for passkeys.

use super::session::{SESSION, dashboard, token};
use super::sign_ins::case;
use super::*;
use crate::management::api::v0::tests::passkeys::authenticator::Authenticator;
use crate::management::api::v0::tests::passkeys::row;

const ORIGIN: &str = "http://localhost";
const LIST: &str = "/admin/v0/passkeys";
/// The one passkey of [`held`], whose id differs in each run.
const ONE: &str = "/admin/v0/passkeys/one";
const ENROL: &str = "/admin/v0/passkeys/register/options";
const ENROLLED: &str = "/admin/v0/passkeys/register/finish";
const SIGN_IN: &str = "/admin/v0/session/passkey/options";
const SIGNED_IN: &str = "/admin/v0/session/passkey/finish";
const LABEL: &str = r#"{"label":"Laptop"}"#;
/// Stands for the answer of the authenticator that the setup sends instead.
const DEVICE: &str = "the answer of an authenticator";

/// What the dashboard's script, with this value of its header, and the browser add to each request.
fn from_page(value: &str) -> Vec<(header::HeaderName, String)> {
    vec![dashboard(value), (header::ORIGIN, ORIGIN.to_owned())]
}

/// The dashboard's page of a server whose passkey origin is `origin`.
fn page(origin: &str) -> Served {
    let options = Options {
        management_password: Some(KEY.to_owned()),
        update_check_disabled: Some(true),
        ..Options::default()
    };
    let config = format!("config-version: 8\nmanagement: {{passkey-origin: '{origin}'}}\n");
    let mut server = served_with(&config, options, |_| {});
    server.headers = from_page("1");
    server
}

/// [`page`] signed in, with the management key sent beside the session.
async fn owned(origin: &str) -> Served {
    let mut server = page(origin);
    let (status, headers, body) = server.call(Method::POST, SESSION, Some(KEY)).await;
    assert_eq!(status, StatusCode::OK);
    server.headers = from_page(&token(&body));
    keep_cookie(&mut server, &headers);
    server.headers.push((header::AUTHORIZATION, format!("Bearer {KEY}")));
    server
}

fn keep_cookie(server: &mut Served, headers: &HeaderMap) {
    let cookie = headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap();
    server.headers.push((header::COOKIE, cookie.to_owned()));
}

/// The answer of `server` to its page.
async fn post(server: &Served, path: &str, body: String) -> (HeaderMap, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("host", "localhost")
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
    for (name, value) in &server.headers {
        request = request.header(name, value);
    }
    let request = request.body(Body::from(body)).unwrap();
    let response = server.app.clone().oneshot(request).await.unwrap();
    assert!(response.status().is_success(), "{path}: {}", response.status());
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (headers, serde_json::from_slice(&body).unwrap())
}

/// `server` with `change` made to each request before it is routed.
fn changed(mut server: Served, change: impl Fn(&mut Request) + Clone + Send + Sync + 'static) -> Served {
    let app = server.app;
    server.app = Router::new().fallback(move |mut request: Request| {
        change(&mut request);
        app.oneshot(request)
    });
    server
}

/// `server` that gets `answer`, whatever is sent.
fn answered(server: Served, answer: String) -> Served {
    changed(server, move |request| *request.body_mut() = Body::from(answer.clone()))
}

/// The answer of `device` to the options of a new passkey.
async fn creation(server: &Served, device: &mut Authenticator) -> String {
    let (_, begun) = post(server, ENROL, LABEL.to_owned()).await;
    let credential = device.create(&begun["public_key"], ORIGIN);
    json!({"ceremony_id": begun["ceremony_id"], "credential": credential}).to_string()
}

async fn enrol(server: &Served, device: &mut Authenticator) {
    let answer = creation(server, device).await;
    post(server, ENROLLED, answer).await;
}

fn off() -> BoxFuture<'static, Served> {
    async { owned("").await }.boxed()
}

fn owner() -> BoxFuture<'static, Served> {
    async { owned(ORIGIN).await }.boxed()
}

fn full() -> BoxFuture<'static, Served> {
    async {
        let server = owned(ORIGIN).await;
        for credential in 0..16 {
            server.state.config.add_passkey(row("localhost", credential)).unwrap();
        }
        server
    }
    .boxed()
}

/// As many enrolments wait for their answer as an address may have.
fn waiting() -> BoxFuture<'static, Served> {
    async {
        let server = owned(ORIGIN).await;
        for _ in 0..8 {
            post(&server, ENROL, LABEL.to_owned()).await;
        }
        server
    }
    .boxed()
}

fn creating() -> BoxFuture<'static, Served> {
    async {
        let server = owned(ORIGIN).await;
        let answer = creation(&server, &mut Authenticator::new(1)).await;
        answered(server, answer)
    }
    .boxed()
}

fn creating_again() -> BoxFuture<'static, Served> {
    async {
        let (server, mut device) = (owned(ORIGIN).await, Authenticator::new(1));
        enrol(&server, &mut device).await;
        let answer = creation(&server, &mut device).await;
        answered(server, answer)
    }
    .boxed()
}

/// A server with one passkey, listed with the key alone.
fn listed_one() -> BoxFuture<'static, Served> {
    async {
        let mut server = page(ORIGIN);
        server.headers.clear();
        server.state.config.add_passkey(row("localhost", 1)).unwrap();
        server
    }
    .boxed()
}

/// A server with one passkey, which [`ONE`] names, and this `If-Match`.
async fn held(condition: Option<&str>) -> Served {
    let mut server = owned(ORIGIN).await;
    let passkey = server.state.config.add_passkey(row("localhost", 1)).unwrap();
    if let Some(condition) = condition {
        server.headers.push((header::IF_MATCH, condition.to_owned()));
    }
    let path = format!("{LIST}/{}", passkey.id);
    changed(server, move |request| {
        if request.uri().path() == ONE {
            *request.uri_mut() = path.parse().unwrap();
        }
    })
}

fn sign_in_page() -> BoxFuture<'static, Served> {
    async { page(ORIGIN) }.boxed()
}

fn sign_in_off() -> BoxFuture<'static, Served> {
    async { page("") }.boxed()
}

/// This machine has sent as many sign-in requests as a minute allows.
fn flooded() -> BoxFuture<'static, Served> {
    async {
        let server = page(ORIGIN);
        let budget = &server.state.passkeys.budget;
        while budget.admit("127.0.0.1", std::time::Instant::now()).is_ok() {}
        server
    }
    .boxed()
}

/// A browser about to send the answer of `device`; `enrolled` says whether that is known.
async fn signing_in(enrolled: bool) -> Served {
    let mut owner = owned(ORIGIN).await;
    let mut device = Authenticator::new(1);
    if enrolled {
        enrol(&owner, &mut device).await;
    } else {
        device.user = vec![7; 16];
    }
    owner.headers = from_page("1");
    let (headers, begun) = post(&owner, SIGN_IN, String::new()).await;
    keep_cookie(&mut owner, &headers);
    let credential = device.get(&begun["public_key"], ORIGIN);
    let answer = json!({"ceremony_id": begun["ceremony_id"], "credential": credential});
    answered(owner, answer.to_string())
}

pub(super) const PASSKEYS: &[Case] = &[
    case("listPasskeys", 200, LIST, "", listed_one),
    case("listPasskeys", 400, "/admin/v0/passkeys?marker=none", "", listed_one),
    case("startPasskeyEnrolment", 200, ENROL, LABEL, owner),
    case("startPasskeyEnrolment", 400, ENROL, r#"{"label":" "}"#, owner),
    case("startPasskeyEnrolment", 404, ENROL, LABEL, off),
    case("startPasskeyEnrolment", 409, ENROL, LABEL, full),
    case("startPasskeyEnrolment", 429, ENROL, LABEL, waiting),
    case("finishPasskeyEnrolment", 201, ENROLLED, DEVICE, creating),
    case("finishPasskeyEnrolment", 400, ENROLLED, "{}", owner),
    case("finishPasskeyEnrolment", 404, ENROLLED, "{}", off),
    case("finishPasskeyEnrolment", 409, ENROLLED, DEVICE, creating_again),
    case("deletePasskey", 204, ONE, "", || held(Some("\"1\"")).boxed()),
    case("deletePasskey", 400, ONE, "", || held(Some("1")).boxed()),
    case("deletePasskey", 404, "/admin/v0/passkeys/none", "", || {
        held(Some("\"1\"")).boxed()
    }),
    case("deletePasskey", 412, ONE, "", || held(Some("\"2\"")).boxed()),
    case("deletePasskey", 428, ONE, "", || held(None).boxed()),
    case("startPasskeySignIn", 200, SIGN_IN, "", sign_in_page),
    case("startPasskeySignIn", 400, SIGN_IN, r#"{"path":"router"}"#, sign_in_page),
    case("startPasskeySignIn", 404, SIGN_IN, "", sign_in_off),
    case("startPasskeySignIn", 429, SIGN_IN, "", flooded),
    case("finishPasskeySignIn", 200, SIGNED_IN, DEVICE, || {
        signing_in(true).boxed()
    }),
    case("finishPasskeySignIn", 400, SIGNED_IN, "{}", sign_in_page),
    case("finishPasskeySignIn", 401, SIGNED_IN, DEVICE, || {
        signing_in(false).boxed()
    }),
    case("finishPasskeySignIn", 404, SIGNED_IN, "{}", sign_in_off),
    case("finishPasskeySignIn", 429, SIGNED_IN, "{}", flooded),
];
