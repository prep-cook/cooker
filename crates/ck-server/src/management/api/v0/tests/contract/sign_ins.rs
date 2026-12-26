//! The cases of the sign-ins and of the import. No provider is asked: starting a Codex
//! sign-in only builds an address.

use super::credentials::blocked;
use super::*;
use crate::management::api::oauth::{self, CallbackRequest};

const ID: &str = "01900000-0000-7000-8000-000000000001";
const STATE: &str = "contract-state";

const START: &str = "/admin/v0/sign-ins";
const ONE: &str = "/admin/v0/sign-ins/01900000-0000-7000-8000-000000000001";
const NONE: &str = "/admin/v0/sign-ins/none";
const PASTE: &str = "/admin/v0/sign-ins/01900000-0000-7000-8000-000000000001/callback";
const SIWC: &str = "/admin/v0/sign-ins/siwc";
const IMPORT: &str = "/admin/v0/credentials/imports";
const ANSWERED: &str = r#"{"redirect_url":"http://localhost:1455/auth/callback?state=contract-state&code=fake-code"}"#;
const STATELESS: &str = r#"{"redirect_url":"http://localhost:1455/auth/callback?code=fake-code"}"#;
const BIND: &str = r#"{"name":"codex-contract.json"}"#;
const FORM: &str = "multipart/form-data; boundary=b";
/// Stands for the form that [`importing`] sends instead.
const ACCOUNT: &str = "a service account";

pub(super) const fn case(
    operation: &'static str,
    status: u16,
    path: &'static str,
    body: &'static str,
    setup: fn() -> BoxFuture<'static, Served>,
) -> Case {
    Case {
        operation,
        status,
        path,
        body,
        setup,
    }
}

fn fresh() -> Served {
    served(KEY, "http://127.0.0.1:1/latest", true)
}

fn plain() -> BoxFuture<'static, Served> {
    async { fresh() }.boxed()
}

/// A server whose `server.port` is 0: no port a callback could be sent on to.
fn unaddressed() -> BoxFuture<'static, Served> {
    let options = Options {
        management_password: Some(KEY.to_owned()),
        ..Options::default()
    };
    async move { served_with("config-version: 8\nserver: {port: 0}\n", options, |_| {}) }.boxed()
}

/// A server where the Codex sign-in [`ID`] waits for its callback.
fn waiting() -> Served {
    let server = fresh();
    server.state.oauth.register_as(STATE, "codex", ID);
    server
}

fn pending() -> BoxFuture<'static, Served> {
    async { waiting() }.boxed()
}

/// The sign-in of [`waiting`] has its answer.
fn answered() -> BoxFuture<'static, Served> {
    async {
        let server = waiting();
        let callback = CallbackRequest {
            state: STATE.into(),
            code: "fake-code".into(),
            ..CallbackRequest::default()
        };
        assert_eq!(oauth::accept(&server.state, &callback, None), Ok(()));
        server
    }
    .boxed()
}

/// This machine has sent as many callbacks as a minute allows.
fn flooded() -> BoxFuture<'static, Served> {
    async {
        let server = waiting();
        while (server.state.callback_limit)
            .admit("127.0.0.1", std::time::Instant::now())
            .is_ok()
        {}
        server
    }
    .boxed()
}

/// A server that stores the Codex credential of [`BIND`]. A binding keeps its device id, so
/// the address of one holds no other random value than that of an ordinary sign-in.
fn with_codex() -> Served {
    let server = fresh();
    let db = server.state.rt.store().credential_backend();
    let document = br#"{"type":"codex","account_id":"fake","access_token":"fake-at","refresh_token":"fake-rt",
        "siwc":{"device_id":"01900000-0000-4000-8000-000000000002"}}"#;
    db.save(&db.auth_dir().join("codex-contract.json"), document).unwrap();
    server.state.publish((*server.state.rt.config()).clone(), None);
    server
}

fn codex() -> BoxFuture<'static, Served> {
    async { with_codex() }.boxed()
}

fn bound() -> BoxFuture<'static, Served> {
    async {
        let server = with_codex();
        let started = crate::management::api::siwc::bind(server.state.clone(), "codex-contract.json".into()).await;
        assert!(started.is_ok());
        server
    }
    .boxed()
}

/// A server that gets, whatever is sent, the form of a service account.
fn importing() -> BoxFuture<'static, Served> {
    async {
        let mut server = fresh();
        let vertex: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../ck-provider/tests/fixtures/vertex_go.json"
        )))
        .unwrap();
        let account = vertex["import"][0]["input"].as_str().unwrap();
        let part = "Content-Disposition: form-data; name=\"file\"; filename=\"account.json\"";
        let form = format!("--b\r\n{part}\r\n\r\n{account}\r\n--b--\r\n");
        let send = axum::middleware::map_request(move |mut request: Request| {
            *request.body_mut() = Body::from(form.clone());
            async { request }
        });
        server.app = server.app.layer(send);
        server.headers.push((header::CONTENT_TYPE, FORM.to_owned()));
        server
    }
    .boxed()
}

/// The document of that service account.
const IMPORTED: &str = "vertex-proj-1-svc@proj-1.iam.gserviceaccount.com.json";

/// [`importing`] where the store cannot write the document of that service account.
fn unwritable() -> BoxFuture<'static, Served> {
    blocked(importing(), IMPORTED).boxed()
}

pub(super) const SIGN_INS: &[Case] = &[
    case("startSignIn", 202, START, r#"{"provider":"codex"}"#, plain),
    case("startSignIn", 400, START, "{}", plain),
    case("startSignIn", 404, START, r#"{"provider":"nope"}"#, plain),
    // The server listens on no port that a callback could be sent on to.
    case(
        "startSignIn",
        500,
        START,
        r#"{"provider":"codex","webui":true}"#,
        unaddressed,
    ),
    case("getSignIn", 200, ONE, "", pending),
    case("getSignIn", 400, "/admin/v0/sign-ins/none?state=s", "", pending),
    case("getSignIn", 404, NONE, "", pending),
    case("cancelSignIn", 200, ONE, "", pending),
    case("cancelSignIn", 400, "/admin/v0/sign-ins/none?state=s", "", pending),
    case("cancelSignIn", 404, NONE, "", pending),
    case("submitSignInCallback", 200, PASTE, ANSWERED, pending),
    case("submitSignInCallback", 400, PASTE, STATELESS, pending),
    case(
        "submitSignInCallback",
        404,
        "/admin/v0/sign-ins/none/callback",
        ANSWERED,
        pending,
    ),
    case("submitSignInCallback", 409, PASTE, ANSWERED, answered),
    case("startSiwcSignIn", 202, SIWC, BIND, codex),
    case("startSiwcSignIn", 400, SIWC, "{}", codex),
    case("startSiwcSignIn", 404, SIWC, r#"{"name":"absent.json"}"#, codex),
    case("startSiwcSignIn", 409, SIWC, BIND, bound),
    case(
        "receiveSignInCallback",
        200,
        "/admin/v0/sign-ins/callback?state=contract-state&code=fake-code",
        "",
        pending,
    ),
    case(
        "receiveSignInCallback",
        400,
        "/admin/v0/sign-ins/callback?code=fake-code",
        "",
        pending,
    ),
    case(
        "receiveSignInCallback",
        404,
        "/admin/v0/sign-ins/callback?state=another&code=fake-code",
        "",
        pending,
    ),
    case(
        "receiveSignInCallback",
        429,
        "/admin/v0/sign-ins/callback?state=contract-state&code=fake-code",
        "",
        flooded,
    ),
    case(
        "postSignInCallback",
        200,
        "/admin/v0/sign-ins/callback",
        r#"{"state":"contract-state","code":"fake-code"}"#,
        pending,
    ),
    case("postSignInCallback", 400, "/admin/v0/sign-ins/callback", "{}", pending),
    case(
        "postSignInCallback",
        404,
        "/admin/v0/sign-ins/callback",
        r#"{"state":"another","code":"fake-code"}"#,
        pending,
    ),
    case(
        "postSignInCallback",
        429,
        "/admin/v0/sign-ins/callback",
        r#"{"state":"contract-state","code":"fake-code"}"#,
        flooded,
    ),
    case("importCredential", 200, IMPORT, ACCOUNT, importing),
    case("importCredential", 400, IMPORT, "{}", plain),
    case("importCredential", 500, IMPORT, ACCOUNT, unwritable),
];

pub(super) const EXEMPT: &[Exemption] = &[("startSiwcSignIn", 500, "needs a failing random source")];
