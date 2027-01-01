//! Candidates: the per-credential values selection reads,
//! computed once per request from the credential and the routing view, and the classified
//! failure of an attempt. [`ProviderCandidate`] implements ck-quota's `Member` and
//! ck-data-control's `Candidate`.

use std::collections::HashMap;
use std::sync::Arc;

use ck_config::routing::Routing;
use ck_data_control::select::{Candidate, Failure, RouteMatch};
use ck_quota::upstream::{Action, Member, Windows, canonical_model};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::codex_siwc;
use crate::credential::Credential;
use crate::exec::{ExecError, FailureScope};
use crate::gostr::GoStr;
use crate::registry::dynamic::{
    OAuthAlias, Registry, credential_prefix, preserve_suffix, provider_key, selection_model, strip_prefix,
};

mod oauth_rules;
use oauth_rules::oauth_error_rules;
pub(crate) use oauth_rules::warn_on_invalid_rules;

mod rules;
pub use rules::{Rules, compat_cooling};

#[derive(Debug, Clone, Deserialize)]
pub struct ErrorRule {
    #[serde(default)]
    pub status: i64,
    #[serde(default)]
    pub r#match: Vec<String>,
    #[serde(default, rename = "match-regex")]
    pub match_regex: Vec<String>,
    #[serde(default)]
    pub action: String,
}

fn metadata<'a>(c: &'a Credential, key: &str) -> Option<&'a Value> {
    // Canonical presence wins even for false, zero and null.
    c.metadata
        .get(key)
        .or_else(|| c.metadata.get(key.replace('_', "-").as_str()))
}

/// A credential's priority tier, as selection reads it.
pub fn priority(c: &Credential) -> i64 {
    integer(c, "priority").unwrap_or(0)
}

fn integer(c: &Credential, key: &str) -> Option<i64> {
    c.attributes
        .get(key)
        .filter(|_| key == "priority")
        .and_then(|s| s.trim().parse().ok())
        .or_else(|| {
            [key.to_owned(), key.replace('_', "-")].iter().find_map(|key| {
                let v = c.metadata.get(key)?;
                v.as_i64()
                    .or_else(|| v.as_str()?.trim().parse().ok())
                    .or_else(|| v.as_f64().map(|n| n as i64))
            })
        })
}

pub(crate) fn boolean(c: &Credential, key: &str) -> Option<bool> {
    let parse = |s: &str| match s.trim() {
        "true" | "True" | "TRUE" | "1" | "t" | "T" => Some(true),
        "false" | "False" | "FALSE" | "0" | "f" | "F" => Some(false),
        _ => None,
    };
    [key.to_owned(), key.replace('_', "-")].iter().find_map(|key| {
        let v = c.metadata.get(key)?;
        v.as_bool()
            .or_else(|| parse(v.as_str()?))
            .or_else(|| v.as_f64().map(|n| n != 0.0))
    })
}

fn oauth(c: &Credential) -> bool {
    c.str("api_key").is_none() && !c.attributes.contains_key("api_key")
}

pub fn weight(c: &Credential) -> i64 {
    let value = if let Some(s) = c.attributes.get("weight").filter(|s| !s.trim().is_empty()) {
        s.trim().parse::<i64>().ok()
    } else if let Some(v) = metadata(c, "weight") {
        v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()).or_else(|| {
            let n = v.as_f64()?;
            (n.fract() == 0.0 && n <= 1_000_000.0).then_some(n as i64)
        })
    } else {
        Some(1)
    };
    value.filter(|n| *n <= 1_000_000).unwrap_or(0).max(0)
}

/// Classifies an attempt failure for retry and cooldown decisions.
pub fn classify(error: &ExecError, credential: &Credential, rules: &Rules) -> Failure {
    let go_status = crate::classify::go_status(error);
    let text = crate::classify::error_text(error);
    Failure {
        status: error.status,
        // A key without credit rests as after any other failed payment.
        go_status: if crate::classify::is_credit_balance_empty(go_status, &text) {
            402
        } else {
            go_status
        },
        retry_after: error.retry_after,
        model_support: crate::classify::is_model_support(go_status, &text),
        cloudflare: crate::classify::is_cloudflare(go_status, &text),
        invalid_grant: crate::classify::is_invalid_grant(go_status, &text),
        credential_scoped: crate::classify::credential_scoped(error),
        quota_exhausted: error.scope == FailureScope::CredentialQuotaExhausted
            || (crate::antigravity::handles(&credential.provider)
                && crate::antigravity_credits::quota_exhausted(error)),
        terms_violation: error.upstream
            && crate::antigravity::handles(&credential.provider)
            && crate::antigravity::terms_violation(go_status, &error.body),
        action: rules.error_action(credential, error),
        text,
    }
}

/// The values that make `c`'s tokens, trimmed, a missing one empty: the access token its
/// requests send, both token partitions with the one not in use, the API key and the switch
/// between the partitions, unset apart from off.
fn token_values(c: &Credential) -> [&str; 10] {
    let text = |keys: &[&str]| {
        let mut values = keys.iter().filter_map(|k| c.str(k)).map(str::trim);
        values.find(|v| !v.is_empty()).unwrap_or_default()
    };
    let siwc = |key: &str| {
        let value = c.metadata.get("siwc").and_then(|siwc| siwc.get(key));
        value.and_then(Value::as_str).map_or("", str::trim)
    };
    let access = text(&["access_token", "accessToken"]);
    let siwc_access = codex_siwc::access_token(c);
    let api_key = c.attributes.get("api_key").filter(|k| !k.is_empty());
    [
        if codex_siwc::enabled(c) { siwc_access } else { access },
        access,
        text(&["refresh_token", "refreshToken"]),
        text(&["id_token", "idToken"]),
        api_key.map_or_else(|| text(&["api_key"]), String::as_str),
        siwc_access,
        siwc("refresh_token"),
        siwc("id_token"),
        siwc("client_id"),
        match codex_siwc::flag(c) {
            None => "unset",
            Some(false) => "false",
            Some(true) => "true",
        },
    ]
}

/// Whether the token state that selects an upstream account has changed.
pub fn credentials_changed(a: &Credential, b: &Credential) -> bool {
    token_values(a) != token_values(b)
}

/// A digest of the active and inactive token sets, the API key and the token selection flag.
/// Length prefixes distinguish different combinations of adjacent values.
pub fn token_fingerprint(c: &Credential) -> String {
    let mut hash = Sha256::new();
    for value in token_values(c) {
        ck_data_control::lcp::field(&mut hash, value.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

/// One credential as a candidate for one route.
#[derive(Clone)]
pub struct ProviderCandidate {
    pub credential: Arc<Credential>,
    pub provider: String,
    pub priority: i64,
    pub weight: i64,
    pub retry_limit: Option<usize>,
    pub cooling_disabled: bool,
    pub selector_names: Vec<String>,
    pub prefix: String,
    /// The model used for cooldown accounting.
    pub model: String,
    /// The model this candidate is asked for in its own namespace: the route model, or a
    /// `load-balancers` target's model.
    pub route_model: String,
    pub windows: Windows,
    pub tokens: String,
}

// No credential and no fingerprint in diagnostics.
impl std::fmt::Debug for ProviderCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderCandidate")
            .field("id", &self.credential.id)
            .field("provider", &self.provider)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl ProviderCandidate {
    /// The candidate values of `c` for `route_model`, its cooldown-key `model`.
    pub fn new(c: Arc<Credential>, rules: &Rules, route_model: &str, model: String, windows: Windows) -> Self {
        let names = selector_names(&c, rules);
        Self {
            provider: provider_key(&c),
            priority: priority(&c),
            weight: weight(&c),
            retry_limit: integer(&c, "request_retry").filter(|n| *n >= 0).map(|n| n as usize),
            cooling_disabled: rules.cooling_disabled(&c),
            selector_names: names,
            prefix: credential_prefix(&c).to_owned(),
            model,
            route_model: route_model.to_owned(),
            windows,
            tokens: token_fingerprint(&c),
            credential: c,
        }
    }
}

/// Reports provider selectors that match no credential or appear twice in an order.
pub fn problems<C: std::borrow::Borrow<Credential>>(cfg: &ck_config::Config, creds: &[C]) -> Vec<String> {
    use crate::gostr::GoStr;
    let login = |c: &Credential| !matches!(c.source, crate::credential::Source::Config { .. });
    let login_matches = |selector: &str, c: &Credential| match selector.split_once('/') {
        None => login(c) && c.provider.go_eq_fold(selector),
        Some((kind, rest)) => {
            login(c)
                && c.provider.go_eq_fold(kind)
                && (c.id.strip_suffix(".json").unwrap_or(&c.id).go_eq_fold(rest)
                    || c.id.go_eq_fold(rest)
                    || c.label.go_eq_fold(rest))
        }
    };
    let names = crate::credentials::entry_names(cfg);
    let routers = cfg.model_routers().map(|router| {
        let name = router.name_for_diagnostics();
        (format!("model-routers {name:?} providers"), router.provider_selectors())
    });
    let blocks = std::iter::once(("routing.providers".to_owned(), cfg.routing_provider_selectors())).chain(routers);
    let mut out = Vec::new();
    for (at, (exclude, order, repeated)) in blocks {
        for s in repeated {
            out.push(format!("{at}: {s:?} is listed twice in order; its first tier applies"));
        }
        for s in exclude.iter().chain(order.iter().flatten()) {
            let known = names.values().any(|n| n.go_eq_fold(s)) || creds.iter().any(|c| login_matches(s, c.borrow()));
            if !known {
                out.push(format!("{at}: {s:?} matches no credential"));
            }
        }
    }
    out
}

/// The `routing.providers` selectors that name `c`: a config
/// credential's `api-keys` entry name; a login file's type, and `type/<file>`,
/// `type/<file>.json` and `type/<account>`.
fn selector_names(c: &Credential, rules: &Rules) -> Vec<String> {
    match &c.source {
        crate::credential::Source::Config { .. } => {
            let name = rules.entry_names.get(&c.id).map(String::as_str).or_else(|| {
                c.attributes
                    .get("compat_name")
                    .map(|n| n.trim())
                    .filter(|n| !n.is_empty())
            });
            vec![name.unwrap_or(&c.provider).to_owned()]
        }
        _ => {
            let file = c.id.strip_suffix(".json").unwrap_or(&c.id);
            let mut names = vec![
                c.provider.clone(),
                format!("{}/{file}", c.provider),
                format!("{}/{}", c.provider, c.id),
            ];
            if !c.label.is_empty() {
                names.push(format!("{}/{}", c.provider, c.label));
            }
            names
        }
    }
}

impl Member for ProviderCandidate {
    fn id(&self) -> &str {
        &self.credential.id
    }
    fn provider(&self) -> &str {
        &self.provider
    }
    fn weight(&self) -> i64 {
        self.weight
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn windows(&self) -> &Windows {
        &self.windows
    }
    fn tokens(&self) -> &str {
        &self.tokens
    }
}

impl Candidate for ProviderCandidate {
    fn selector_names(&self) -> &[String] {
        &self.selector_names
    }
    fn prefix(&self) -> &str {
        &self.prefix
    }
    fn priority(&self) -> i64 {
        self.priority
    }
    fn disabled(&self) -> bool {
        self.credential.disabled
    }
    fn retry_limit(&self) -> Option<usize> {
        self.retry_limit
    }
    fn cooling_disabled(&self) -> bool {
        self.cooling_disabled
    }
    fn revision(&self) -> u64 {
        self.credential.revision
    }
}

/// Returns the cooldown-key model if the credential serves the route and the registry supports it.
pub fn admission(
    registry: &Registry,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    providers: &[String],
    c: &Credential,
    route_model: &str,
) -> Option<String> {
    let provider = provider_key(c);
    if !providers.contains(&provider) {
        return None;
    }
    let key = selection_model(aliases, c, route_model);
    let route = canonical_model(route_model);
    if route.is_empty() {
        return Some(key);
    }
    let selection_key = canonical_model(&key);
    (registry.client_supports(&c.id, route)
        || (selection_key != route && registry.client_supports(&c.id, selection_key)))
    .then_some(key)
}

/// Candidate merging: every credential that may serve `route`, in credential order. A plain
/// route merges the credentials of every provider the registry lists for it (one public
/// name over several entries); a `load-balancers` route takes, for each target, the
/// credentials of the entries named like it that support the target's model.
pub fn candidates(
    registry: &Registry,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    credentials: &[Arc<Credential>],
    route: &RouteMatch,
    targets: Option<&[ck_config::routing::Target]>,
    rules: &Rules,
    windows: &dyn Fn(&Credential) -> Windows,
) -> Vec<ProviderCandidate> {
    let mut out = Vec::new();
    let discovered = targets
        .is_none()
        .then(|| registry.discovered_alias(&route.model))
        .flatten()
        .filter(|_| route.providers.iter().any(|p| p == crate::xai::PROVIDER));
    for c in credentials {
        let (route_model, model) = match targets {
            None => {
                let Some((model, key)) = plain_target(registry, aliases, route, c, discovered) else {
                    continue;
                };
                (model, key)
            }
            Some(targets) => {
                let entry = c.attributes.get("compat_name").map(|n| n.trim()).unwrap_or_default();
                let entry = if entry.is_empty() {
                    "openai-compatibility"
                } else {
                    entry
                };
                let Some(t) = targets.iter().find(|t| ck_config::routing::eq_fold(&t.provider, entry)) else {
                    continue;
                };
                // A target names the entry's model without its prefix; with
                // `force-model-prefix` only the prefixed name is registered, and the target
                // still reaches it (the setting does not hide a
                // load-balancer route or its targets).
                let providers = [provider_key(c)];
                let prefix = credential_prefix(c);
                let prefixed = (!prefix.is_empty()).then(|| format!("{prefix}/{}", t.model));
                match admission(registry, aliases, &providers, c, &t.model) {
                    Some(m) => (t.model.clone(), m),
                    None => {
                        match prefixed.and_then(|p| admission(registry, aliases, &providers, c, &p).map(|m| (p, m))) {
                            Some(found) => found,
                            None => continue,
                        }
                    }
                }
            }
        };
        out.push(ProviderCandidate::new(
            Arc::clone(c),
            rules,
            &route_model,
            model,
            windows(c),
        ));
    }
    out
}

fn plain_target(
    registry: &Registry,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    route: &RouteMatch,
    c: &Credential,
    discovered: Option<&str>,
) -> Option<(String, String)> {
    let Some(id) = discovered else {
        let key = admission(registry, aliases, &route.providers, c, &route.model)?;
        return Some((route.model.clone(), key));
    };
    if !registry.xai_source(c, id) {
        return None;
    }
    let model = preserve_suffix(id, &route.model);
    let key = admission(registry, aliases, &route.providers, c, &model)?;
    // An operator mapping of the destination must not change the discovered wire ID.
    (key == strip_prefix(&model, c)).then_some((model, key))
}

/// Resolves a model by exact name, then by lowercase name. A load balancer supplies
/// the provider keys of its entries in target order.
pub fn route_match(
    registry: &Registry,
    credentials: &[Arc<Credential>],
    model: &str,
    load_balancers: &[ck_config::routing::LoadBalancer],
) -> (RouteMatch, Option<Vec<ck_config::routing::Target>>) {
    let base = canonical_model(model);
    let lb = load_balancers
        .iter()
        .find(|lb| lb.name == base)
        .or_else(|| load_balancers.iter().find(|lb| lb.name.go_lower() == base.go_lower()));
    match lb {
        Some(lb) => {
            let mut providers: Vec<String> = Vec::new();
            for t in &lb.targets {
                for c in credentials {
                    let entry = c.attributes.get("compat_name").map(|n| n.trim()).unwrap_or_default();
                    let entry = if entry.is_empty() {
                        "openai-compatibility"
                    } else {
                        entry
                    };
                    let key = provider_key(c);
                    if ck_config::routing::eq_fold(&t.provider, entry) && !providers.contains(&key) {
                        providers.push(key);
                    }
                }
            }
            (
                RouteMatch {
                    model: model.to_owned(),
                    providers,
                    load_balancer: Some(lb.targets.iter().map(|t| t.provider.clone()).collect()),
                    retry_round: 0,
                },
                Some(lb.targets.clone()),
            )
        }
        None => (
            RouteMatch {
                model: model.to_owned(),
                providers: if registry.discovered_alias(model).is_some() {
                    vec![crate::xai::PROVIDER.to_owned()]
                } else {
                    registry.providers(base)
                },
                load_balancer: None,
                retry_round: 0,
            },
            None,
        ),
    }
}

#[cfg(test)]
#[path = "candidate_tests.rs"]
mod tests;
