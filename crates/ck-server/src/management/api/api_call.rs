//! What the requests made with a credential share (Go api_tools.go): the credential's
//! token, the client through its proxy, and gin's struct binding. `POST /admin/v0/probes`
//! (v0/quota_probes.rs) and the declarative quota probe (quota_probe.rs) send with them.

use ck_config::gostr::GoStr;
use ck_provider::credential::Credential;
use ck_provider::credentials;
use ck_provider::proxy::Proxy;
use serde_json::Value;

use super::Management;
use super::auth_files::auth_kind;

/// The members of the first JSON value in `body` (what follows it is never read) that
/// `select` names, in order with duplicates kept; empty for null; `None` when the value
/// is not an object. Other members are skipped unconverted (`IgnoredAny`), as
/// `encoding/json` skips unknown fields.
fn first_members<K>(body: &[u8], select: impl Fn(&str) -> Option<K>) -> Option<Vec<(K, Value)>> {
    use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
    struct Seed<F>(F);
    impl<'de, K, F: Fn(&str) -> Option<K>> DeserializeSeed<'de> for Seed<F> {
        type Value = Vec<(K, Value)>;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de, K, F: Fn(&str) -> Option<K>> Visitor<'de> for Seed<F> {
        type Value = Vec<(K, Value)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object or null")
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(key) = map.next_key::<String>()? {
                match (self.0)(&key) {
                    Some(k) => out.push((k, map.next_value()?)),
                    None => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(out)
        }
    }
    Seed(select)
        .deserialize(&mut serde_json::Deserializer::from_slice(body))
        .ok()
}

/// gin `ShouldBindJSON` into a struct with these JSON field names: each matching
/// member as its field's index, in order; see [`first_members`].
pub(super) fn bind_struct(body: &[u8], fields: &[&str]) -> Option<Vec<(usize, Value)>> {
    first_members(body, |key| go_field(fields, key))
}

/// The struct field `key` decodes into (`encoding/json`): an exact name first, else
/// the first name equal under Unicode case folding.
pub(super) fn go_field(fields: &[&str], key: &str) -> Option<usize> {
    fields
        .iter()
        .position(|f| *f == key)
        .or_else(|| fields.iter().position(|f| f.go_eq_fold(key)))
}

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

/// Go `apiCallTransport`: the request's proxy, else the first set of the credential's own
/// proxy, its API-key config entry's proxy and the global proxy, else a direct connection.
/// Environment proxies are never used; `None` only if not even a direct client can be
/// built.
pub(super) fn client_for(
    state: &Management,
    credential: Option<&Credential>,
    request_proxy: &str,
) -> Option<wreq::Client> {
    // Never called with a blank value. A proxy that is unusable or cannot be built gets the
    // client that refuses, so nothing leaves by another way.
    let build = |raw: &str| state.clients.get(&Proxy::parse(raw));
    if !request_proxy.is_empty() {
        return Some(build(request_proxy));
    }
    let cfg = state.rt.config();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(c) = credential {
        let own = c
            .attributes
            .get("proxy_url")
            .map(String::as_str)
            .or_else(|| c.str("proxy_url"))
            .unwrap_or_default();
        candidates.push(own.trim().to_owned());
        if auth_kind(c) == Some("apikey") {
            candidates.push(credentials::api_key_config_proxy(&cfg, c));
        }
    }
    let global = cfg
        .document
        .get("requests")
        .and_then(|r| r.get("proxy-url"))
        .and_then(serde_yaml_ng::Value::as_str)
        .unwrap_or_default();
    candidates.push(global.trim().to_owned());
    match candidates.iter().find(|p| !p.is_empty()) {
        Some(proxy) => Some(build(proxy)),
        None => state.clients.try_get(&Proxy::Direct),
    }
}
