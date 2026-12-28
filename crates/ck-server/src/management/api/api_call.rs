//! The token and HTTP client shared by probes that use a credential.

use ck_provider::credential::Credential;
use ck_provider::proxy::Proxy;
use serde_json::Value;

use super::Management;

/// Go `tokenValueFromMetadata` then the `api_key` / `session_token` attributes.
pub(super) fn token_for(c: &Credential) -> String {
    let meta = |key: &str| {
        c.metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let nested = || {
        let token = c.metadata.get("token")?.as_object()?;
        ["access_token", "accessToken"]
            .iter()
            .filter_map(|k| token.get(*k)?.as_str())
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_owned)
    };
    meta("accessToken")
        .or_else(|| meta("access_token"))
        .or_else(nested)
        .or_else(|| meta("token"))
        .or_else(|| meta("id_token"))
        .or_else(|| meta("api_key"))
        .or_else(|| meta("session_token"))
        .or_else(|| meta("cookie"))
        .or_else(|| {
            ["api_key", "session_token"]
                .iter()
                .filter_map(|k| c.attributes.get(*k))
                .map(|v| v.trim())
                .find(|v| !v.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// Probes use the explicit override or the inference proxy, but never environment proxies.
pub(super) fn client_for(
    state: &Management,
    credential: Option<&Credential>,
    request_proxy: &str,
) -> Option<wreq::Client> {
    let cfg = state.rt.config();
    let proxy = if !request_proxy.is_empty() {
        Proxy::parse(request_proxy)
    } else if let Some(credential) = credential {
        Proxy::effective(credential, &cfg)
    } else {
        Proxy::parse(cfg.proxy_url())
    };
    match proxy {
        Proxy::Inherit => state.clients.try_get(&Proxy::Direct),
        proxy => Some(state.clients.get(&proxy)),
    }
}
