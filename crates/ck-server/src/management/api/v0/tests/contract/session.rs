//! The cases of the dashboard's session.

use super::*;

pub(super) const SESSION: &str = "/admin/v0/session";

pub(super) const DASHBOARD_SESSION: &[Case] = &[
    Case {
        operation: "createSession",
        status: 200,
        path: SESSION,
        body: r#"{"remember": true, "path": "/router/"}"#,
        setup: || async { keyed() }.boxed(),
    },
    Case {
        operation: "createSession",
        status: 200,
        path: SESSION,
        body: "",
        setup: || async { keyed() }.boxed(),
    },
    Case {
        operation: "createSession",
        status: 400,
        path: SESSION,
        body: r#"{"path": "router/"}"#,
        setup: || async { keyed() }.boxed(),
    },
    Case {
        operation: "createSession",
        status: 400,
        path: SESSION,
        body: r#"{"remeber": true}"#,
        setup: || async { keyed() }.boxed(),
    },
    Case {
        operation: "createSession",
        status: 400,
        path: SESSION,
        body: r#"{"Remember": true}"#,
        setup: || async { keyed() }.boxed(),
    },
    Case {
        operation: "createSession",
        status: 409,
        path: SESSION,
        body: "",
        setup: || async { key_changed() }.boxed(),
    },
    Case {
        operation: "getSession",
        status: 204,
        path: SESSION,
        body: "",
        setup: || signed_in().boxed(),
    },
    Case {
        operation: "deleteSession",
        status: 204,
        path: SESSION,
        body: "",
        setup: || signed_in().boxed(),
    },
];

/// A server with the management key.
fn keyed() -> Served {
    served(KEY, "http://127.0.0.1:1/latest", true)
}

/// A server whose sessions already follow a key published after the config its requests read,
/// as when the key is replaced while a sign-in is checked.
fn key_changed() -> Served {
    let server = keyed();
    let mut cfg = ck_config::Config::default();
    cfg.management.secret_key = "published since".into();
    server.state.access.sessions.config_published(&cfg);
    server
}

/// A server with a signed-in dashboard.
async fn signed_in() -> Served {
    let server = keyed();
    let (status, headers, body) = server.call(Method::POST, SESSION, Some(KEY)).await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap();
    Served {
        headers: vec![(header::COOKIE, cookie.to_owned()), dashboard(&token(&body))],
        ..server
    }
}

/// The secret that a sign-in answered.
pub(super) fn token(body: &str) -> String {
    let body: Value = serde_json::from_str(body).unwrap();
    body["dashboard_token"].as_str().unwrap().to_owned()
}

/// The dashboard's header with `value`.
pub(super) fn dashboard(value: &str) -> (header::HeaderName, String) {
    (header::HeaderName::from_static("x-ck-dashboard"), value.to_owned())
}
