//! A request's session identity for affinity and executors (Go `session.Enrich` and
//! `SessionAffinitySelector.Pick`'s identity step). The extraction rules live in the
//! parent `session` module so executors share them.

use http::HeaderMap;

use crate::format::Format;
use crate::session as identity;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    /// Go `ExtractSessionID`: the affinity session and the executors' session.
    pub id: Option<String>,
    /// The parent or prompt-cache conversation alias (Go fallback ID).
    pub parent: Option<String>,
    /// The session forked from `parent`.
    pub fork: bool,
    /// Go `derived_session_id` (see [`identity::derive_id`]).
    pub derived: Option<String>,
    /// A client header, body field or execution session named the session (Go
    /// `extractExplicitSessionIDs`). Without one, session affinity asks the LCP matcher
    /// first (`crate::session::lcp`).
    pub explicit: bool,
    /// Where `id` came from, for the usage record (not in Go): an explicit source
    /// ([`identity::SessionInfo::source`]), `derived` (Go `derived_session_id`: the
    /// leading instructions and first user input) or `messages` (the first-messages
    /// hash); empty without `id`.
    pub source: &'static str,
}

/// Resolves the session of a request in `format` from its client headers and body.
/// `caller` is the matched client key; it scopes the derived identity.
pub fn resolve(format: Format, headers: &HeaderMap, body: &[u8], execution: Option<&str>, caller: &str) -> Session {
    let request = identity::Body::new(body);
    let (mut primary, mut parent, fork, mut source) = identity::explicit_session(headers, &request, execution);
    let explicit = !primary.is_empty();
    let mut derived = None;
    if !explicit {
        let scope = identity::caller_scope(caller);
        derived = identity::derive_unnamed(format, headers, &request, &scope);
        (primary, parent) = identity::fallback_session_ids(body, derived.as_deref());
        source = match primary.as_str() {
            "" => "",
            id if id.starts_with("derived:") => "derived",
            _ => "messages",
        };
    }
    let some = |s: String| (!s.is_empty()).then(|| identity::bound_session_identity(&s));
    Session {
        id: some(primary),
        parent: some(parent),
        fork,
        derived,
        explicit,
        source,
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderName, HeaderValue};

    use crate::format::Format;
    use crate::session::{self as identity, Meta};
    use serde_json::Value;

    /// The case's request headers. Values hyper would reject (control characters) never
    /// reach a route.
    fn headers_of(case: &Value) -> super::HeaderMap {
        let mut headers = super::HeaderMap::new();
        for pair in case["headers"].as_array().into_iter().flatten() {
            let name = HeaderName::from_bytes(pair[0].as_str().unwrap().as_bytes()).unwrap();
            if let Ok(value) = HeaderValue::from_bytes(pair[1].as_str().unwrap().as_bytes()) {
                headers.append(name, value);
            }
        }
        headers
    }

    fn assert_info(name: &str, info: Option<&identity::SessionInfo>, go: &Value) {
        match (info, go.as_object()) {
            (None, None) => {}
            (Some(info), Some(go)) => {
                let s = |k: &str| go.get(k).and_then(Value::as_str).unwrap_or_default();
                let b = |k: &str| go.get(k).and_then(Value::as_bool).unwrap_or_default();
                assert_eq!(info.session_id, s("session_id"), "{name} session");
                assert_eq!(info.parent_session_id, s("parent_session_id"), "{name} parent");
                assert_eq!(info.is_fork, b("is_fork"), "{name} fork");
            }
            (rust, go) => panic!("{name}: rust {rust:?}, go {go:?}"),
        }
    }

    #[test]
    fn explicit_aliases_and_standalone_forks_suppress_derivation() {
        let mut headers = super::HeaderMap::new();
        for (fields, id) in [
            (r#""actionID":"a""#, "task:a"),
            (r#""metadata":{"action_id":"a"}"#, "task:a"),
            (r#""metadata":{"child_session_id":"s"}"#, "session:s"),
            (r#""extra_body":{"sessionId":"s"}"#, "session:s"),
        ] {
            let body = format!(r#"{{{fields},"messages":[{{"role":"user","content":"hi"}}]}}"#);
            let session = super::resolve(Format::OpenAI, &headers, body.as_bytes(), None, "caller");
            assert_eq!(session.id.as_deref(), Some(id));
            assert!(session.explicit && session.derived.is_none());
        }
        let body = br#"{"messages":[{"role":"user","content":"hi"}]}"#;
        headers.insert("Thread_id", HeaderValue::from_static("t"));
        let session = super::resolve(Format::OpenAI, &headers, body, None, "caller");
        assert_eq!(session.id.as_deref(), Some("codex:t"));
        assert!(session.explicit && session.derived.is_none());

        headers.clear();
        let body = br#"{"forked_from_thread_id":"t","messages":[{"role":"user","content":"hi"}]}"#;
        let session = super::resolve(Format::OpenAI, &headers, body, None, "caller");
        assert!(session.id.unwrap().starts_with("msg:"));
        assert!(!session.explicit && session.derived.is_none());
    }

    /// Goldens from Go `session.ExtractSessionInfo`, `session.Enrich` and
    /// `auth.ExtractSessionID` (tests/reference/server/main.go).
    #[test]
    fn identity_matches_go() {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/session_go.json")).unwrap();
        let cases = fixture["session"].as_array().unwrap();
        assert!(cases.len() >= 50);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let headers = headers_of(case);
            let payload = case["payload"].as_str().unwrap().as_bytes();
            let execution = case["execution"].as_str().filter(|s| !s.is_empty());
            let format = Format::parse(case["format"].as_str().unwrap()).unwrap();
            let scope = identity::caller_scope(case["client_key"].as_str().unwrap());
            assert_eq!(scope, case["caller_scope"].as_str().unwrap(), "{name} caller scope");

            let info = identity::extract_session_info(&headers, payload, execution);
            assert_info(name, info.as_ref(), &case["info"]);

            let derived = identity::derived_id(format, &headers, payload, execution, &scope);
            assert_eq!(
                derived.as_deref().unwrap_or_default(),
                case["derived"].as_str().unwrap(),
                "{name} derived"
            );
            let canonical = info.as_ref();
            assert_eq!(
                canonical.map_or("", |i| i.session_id.as_str()),
                case["canonical"].as_str().unwrap(),
                "{name} canonical"
            );
            assert_eq!(
                canonical.map_or("", |i| i.parent_session_id.as_str()),
                case["parent"].as_str().unwrap(),
                "{name} parent metadata"
            );
            let meta = Meta {
                execution_session: execution,
                derived: derived.as_deref(),
            };
            assert_eq!(
                identity::extract_session_id(&headers, payload, &meta),
                case["session_id"].as_str().unwrap(),
                "{name} session id"
            );
            let bare = Meta {
                execution_session: execution,
                derived: None,
            };
            assert_eq!(
                identity::extract_session_id(&headers, payload, &bare),
                case["hash_session_id"].as_str().unwrap(),
                "{name} hash session id"
            );
            let resolved = super::resolve(
                format,
                &headers,
                payload,
                execution,
                case["client_key"].as_str().unwrap(),
            );
            assert_eq!(resolved.derived, derived, "{name} resolved derived");
            assert_eq!(
                resolved.id.as_deref().unwrap_or_default(),
                case["session_id"].as_str().unwrap(),
                "{name} resolved"
            );
        }
    }
}
