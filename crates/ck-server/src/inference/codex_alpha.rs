//! Codex Alpha Search (`Server.codexAlphaSearch`, internal/api/server_routes.go):
//! `POST /v1/alpha/search` and `POST /backend-api/codex/alpha/search`.
//!
//! A search is served on Codex credentials the policy `codex_alpha_search_v1` admits (OAuth
//! logins, and API keys with `alpha-search: true`). An upstream refusal fails over to the next
//! credential before anything reaches the client.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use axum::routing::post;
use axum::{Extension, Router};
use ck_config::Config;
use ck_data_control::select::RouteMatch;
use ck_provider::credential::Credential;
use ck_provider::exec::Caller;
use ck_provider::json;

use crate::Runtime;
use crate::flow::{self, Protocol};
use crate::http::body_limit::Limit;

pub(crate) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/v1/alpha/search", post(search))
        .route("/backend-api/codex/alpha/search", post(search))
}

async fn search(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: Request,
) -> Response {
    let codex = req.uri().path().starts_with("/backend-api/");
    flow::handle(Protocol::Search { codex }, None, rt, caller, headers, limit, req).await
}

/// The model the body names, after setting the session its `id` names: Go selects with
/// `X-Session-ID` set from it, an explicit session.
pub(crate) fn routing(body: &[u8], headers: &mut HeaderMap) -> String {
    let (id, model) = fields(body);
    if let Ok(value) = HeaderValue::from_bytes(id.as_bytes())
        && !id.is_empty()
    {
        headers.insert("x-session-id", value);
    }
    model
}

/// Codex serves every search; the model only narrows its credentials.
pub(crate) fn route(model: &str) -> RouteMatch {
    RouteMatch {
        model: model.to_owned(),
        providers: vec!["codex".into()],
        ..RouteMatch::default()
    }
}

/// `codex_alpha_search_v1`: a credential the policy refuses is no candidate for a search, so
/// it neither answers the request nor spends a retry slot.
pub(crate) fn admits(protocol: Protocol, rt: &Runtime, cfg: &Config, credential: &Credential) -> bool {
    !matches!(protocol, Protocol::Search { .. }) || rt.executors.codex.alpha_allowed(credential, cfg)
}

/// `json.Unmarshal(body, &struct{ ID, Model string })`, trimmed: keys match
/// case-insensitively and the last duplicate wins; a null or non-string value leaves the
/// field as it was; invalid JSON or a non-object sets nothing.
fn fields(body: &[u8]) -> (String, String) {
    let (mut id, mut model) = (String::new(), String::new());
    let text = String::from_utf8_lossy(body);
    if !json::valid_nested(text.as_bytes()) {
        return (id, model);
    }
    let root = json::parse(text.as_bytes());
    if root.is_object() {
        root.each(|key, value| {
            let slot = match key.str().as_ref() {
                k if k.eq_ignore_ascii_case("id") => &mut id,
                k if k.eq_ignore_ascii_case("model") => &mut model,
                _ => return true,
            };
            if value.kind == json::Kind::String {
                *slot = value.str().into_owned();
            }
            true
        });
    }
    (id.trim().to_owned(), model.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go `encoding/json` into `struct{ ID, Model string }`.
    #[test]
    fn routing_fields_decode_like_go() {
        let r = |s: &str| fields(s.as_bytes());
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            r(r#"{"id":"s","id":"t","model":"unregistered","query":"q"}"#),
            pair("t", "unregistered"),
            "duplicates: last wins, other fields kept"
        );
        assert_eq!(r(r#"{"ID":" a ","Model":"m"}"#), pair("a", "m"), "keys fold case");
        assert_eq!(
            r(r#"{"id":1,"model":"m","id":null}"#),
            pair("", "m"),
            "type errors skip only that field"
        );
        assert_eq!(r(r#"{"id":"a","model":"m""#), pair("", ""), "invalid JSON sets nothing");
        assert_eq!(r("[1]"), pair("", ""));
    }

    /// Go sets `X-Session-ID` from the body's `id` before it selects.
    #[test]
    fn the_body_id_is_the_session() {
        let mut headers = HeaderMap::new();
        for id in ["s", "会话"] {
            let body = format!(r#"{{"id":"{id}","model":"m"}}"#);
            assert_eq!(routing(body.as_bytes(), &mut headers), "m");
            assert_eq!(headers["x-session-id"].as_bytes(), id.as_bytes());
        }
    }
}

#[cfg(test)]
#[path = "codex_alpha_tests.rs"]
mod route_tests;
