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

use crate::credential::Credential;
use crate::exec::ExecError;
use crate::gostr::GoStr;
use crate::registry::dynamic::{OAuthAlias, Registry, credential_prefix, provider_key, selection_model};

mod oauth_rules;
use oauth_rules::oauth_error_rules;

mod rules;
pub use rules::{Rules, compat_cooling};

/// Old `ErrorAction` is ck-quota's `Action` (the same four fields).
pub type ErrorAction = Action;

#[derive(Debug, Clone, Deserialize)]
pub struct ErrorRule {
    #[serde(default)]
    pub status: i64,
    #[serde(default)]
    pub r#match: Vec<String>,
    #[serde(default, rename = "match-regexr")]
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

fn boolean(c: &Credential, key: &str) -> Option<bool> {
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

/// Classifies an attempt's error for selection (old `apply`'s reads of `classify` plus
/// `error_action`), as ck-data-control's `Failure`.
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
        terms_violation: error.upstream
            && crate::antigravity::handles(&credential.provider)
            && crate::antigravity::terms_violation(go_status, &error.body),
        action: rules.error_action(credential, error),
        text,
    }
}

/// The token fingerprint: every value old `credentials_changed`
/// compares, normalized the same way, each length-prefixed with ck-data-control's `field`
/// into one SHA-256. Two credentials have equal fingerprints exactly when the old function
/// called them unchanged (barring hash collisions). No secret appears in the result.
pub fn token_fingerprint(c: &Credential) -> String {
    let text = |c: &Credential, keys: &[&str]| {
        keys.iter()
            .find_map(|k| {
                c.metadata
                    .get(*k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_default()
            .to_owned()
    };
    let siwc = |c: &Credential, key: &str| {
        c.metadata
            .get("siwc")
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .map_or("", str::trim)
            .to_owned()
    };
    let api_key = |c: &Credential| {
        c.attributes
            .get("api_key")
            .filter(|k| !k.is_empty())
            .cloned()
            .unwrap_or_else(|| text(c, &["api_key"]))
    };
    let parse_bool = |s: &str| match s.trim() {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    };
    let use_siwc = |c: &Credential| {
        let value = c.metadata.get("use_siwc")?;
        value
            .as_bool()
            .or_else(|| parse_bool(value.as_str()?))
            .or_else(|| value.as_f64().map(|n| n != 0.0))
    };
    let effective_access_token = |c: &Credential| {
        let attribute = c.attributes.get("use_siwc").and_then(|v| parse_bool(v)) == Some(true);
        if attribute || use_siwc(c) == Some(true) {
            siwc(c, "access_token")
        } else {
            text(c, &["access_token", "accessToken"])
        }
    };
    let mut hash = Sha256::new();
    let mut put = |v: &str| ck_data_control::lcp::field(&mut hash, v.as_bytes());
    put(&effective_access_token(c));
    for keys in [
        &["access_token", "accessToken"][..],
        &["refresh_token", "refreshToken"],
        &["id_token", "idToken"],
    ] {
        put(&text(c, keys));
    }
    put(&api_key(c));
    for k in ["access_token", "refresh_token", "id_token", "client_id"] {
        put(&siwc(c, k));
    }
    put(match use_siwc(c) {
        None => "unset",
        Some(false) => "false",
        Some(true) => "true",
    });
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
    /// The cooldown-key model (old `admission`'s return value).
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

/// Old `Providers::problems`: what is wrong with the config's `providers` blocks (`routing` and
/// every `model-routers` entry) given `creds`: selectors that match no credential, and
/// selectors an `order` lists twice. The runtime logs them at construction and on every publication.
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
    let routers = cfg.document["model-routers"].as_sequence().into_iter().flatten();
    let blocks = std::iter::once(("routing.providers".to_owned(), &cfg.document["routing"]["providers"])).chain(
        routers.map(|r| {
            let name = r["name"].as_str().unwrap_or_default().trim();
            (format!("model-routers {name:?} providers"), &r["providers"])
        }),
    );
    let mut out = Vec::new();
    for (at, block) in blocks {
        let (exclude, order, repeated) = ck_config::routing::parse_providers(block);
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

/// The `routing.providers` selectors that name `c` (old `Providers::matches`): a config
/// credential's `api-keys` entry name; a login file's type, and `type/<file>`,
/// `type/<file>.json` and `type/<account>`.
fn selector_names(c: &Credential, rules: &Rules) -> Vec<String> {
    match &c.source {
        crate::credential::Source::Config { .. } => {
            // The baseline Providers::name uses the config entry name across all families.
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

/// Old `admission` for one credential and route model: the
/// provider serves the route and the registry supports the model; returns the cooldown-key
/// model. Every configured credential has an executor.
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
    for c in credentials {
        let (route_model, model) = match targets {
            None => match admission(registry, aliases, &route.providers, c, &route.model) {
                Some(m) => (route.model.clone(), m),
                None => continue,
            },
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

/// The route of `model` (old `Selection` construction): the providers the registry lists
/// for it (exact name, then lowercased), or, for a `load-balancers` name, the provider keys
/// of its targets' entries in target order.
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
                providers: registry.providers(base),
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
