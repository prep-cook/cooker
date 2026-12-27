//! Authentication and default identity for OpenAI-compatible requests.

use crate::credential::Credential;
use crate::openai_compat::USER_AGENT;
use crate::openai_compat_exec::Route;
use crate::openai_compat_http::GoHeaders;
use crate::types::Client;

fn base_headers(api_key: &str, content_type: &str) -> GoHeaders {
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", content_type);
    if !api_key.is_empty() {
        headers.set("Authorization", format!("Bearer {api_key}"));
    }
    headers.set("User-Agent", USER_AGENT);
    headers
}

pub(crate) fn request_headers(
    route: &Route,
    credential: &Credential,
    client: &Client<'_>,
    content_type: &str,
) -> GoHeaders {
    let session = crate::session::cpa_session_id(client.session);
    headers(
        &route.key,
        content_type,
        crate::headers::custom_headers(&credential.attributes, client.headers, session.as_deref()),
        route.api_auth,
    )
}

fn headers(api_key: &str, content_type: &str, custom: Vec<(String, String)>, api_auth: bool) -> GoHeaders {
    let mut headers = base_headers(api_key, content_type);
    for (name, value) in custom {
        headers.set(&name, value);
    }
    if api_auth {
        headers.set("User-Agent", USER_AGENT);
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_openapi_bearer_uses_cooker_identity() {
        let headers = headers("fake-token", "application/json", Vec::new(), false);
        assert_eq!(headers.get("User-Agent"), Some("cooker"));
        assert_eq!(headers.get("Authorization"), Some("Bearer fake-token"));
    }

    #[test]
    fn vertex_openapi_keeps_user_agent_precedence() {
        for (api_auth, want) in [(false, "custom"), (true, "cooker")] {
            let custom = vec![("user-agent".into(), "custom".into())];
            let headers = headers("fake-token", "application/json", custom, api_auth);
            assert_eq!(headers.get("User-Agent"), Some(want));
        }
    }
}
