//! `routing` and `load-balancers`: the configured values only. The quota
//! side (`CoolingRules`) and the provider side (error rules, account switches) are built from
//! this view by their owners; ck-config depends on neither.

use std::time::Duration;

use anyhow::{Context, bail};
use serde_yaml_ng::{Mapping, Value};

use crate::gostr::GoStr;
use crate::validate::parse_duration;
use crate::{ValidationPath, go_string, lookup};

/// The configured in-tier strategy (old `Strategy` plus `Random`). ck-data-control maps it
/// exhaustively onto ck-quota's own `Strategy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Strategy {
    /// Unset is random, uniform in the tier (owner 2026-11-19).
    #[default]
    Random,
    RoundRobin,
    FillFirst,
    WeightedRoundRobin,
    /// cooker addition (`soonest-reset`).
    SoonestReset,
}

/// The routing view (old `Policy` without the cooldown policy of `CoolingRules` and the
/// error rules of ck-provider).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Routing {
    pub strategy: Strategy,
    /// routing.retry.request-retry: int, default 0 (additional rounds).
    pub request_retry: usize,
    /// routing.retry.max-retry-credentials: int, default 0 (unlimited per round).
    pub max_retry_credentials: usize,
    /// routing.retry.max-retry-interval: int seconds, default 0 (no positive waits).
    pub max_retry_interval: Duration,
    /// routing.cooldown.disable-cooling: the global fallback of the account switch.
    pub disable_cooling: bool,
    /// routing.cooldown.transient-error-cooldown-seconds: int, 0 = 60s, negative disables.
    pub transient_error_cooldown_seconds: i64,
    /// routing.session-affinity: on when unset.
    pub session_affinity: bool,
    /// routing.session-affinity-ttl: duration string, default 1h.
    pub session_affinity_ttl: Duration,
    pub session_affinity_subagents: bool,
    /// routing.cooldown.save-cooldown-status.
    pub save_cooldown_status: bool,
    /// routing.cooldown.max-trusted-cooldown (cooker only).
    pub max_trusted_cooldown: Duration,
    /// routing.force-model-prefix.
    pub force_model_prefix: bool,
    /// routing.providers.
    pub providers: Providers,
    /// What the old code logged while reading (an unreadable `max-trusted-cooldown`, a
    /// selector listed twice). ck-config does not log; the assembly layer does.
    pub warnings: Vec<String>,
}

impl Default for Routing {
    fn default() -> Self {
        normalize(RawRouting::default())
    }
}

/// `routing.providers` (old `Providers` without the credential names, which ck-data-control
/// matches): `exclude`, then `order` tiers top down, each listing its selectors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Providers {
    pub exclude: Vec<String>,
    pub order: Vec<Vec<String>>,
}

/// One `load-balancers` entry: a public route whose tiers are its
/// targets, left to right.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoadBalancer {
    pub name: String,
    pub targets: Vec<Target>,
}

/// `<provider>/<model>`: an `openai-compatibility` entry name and a model it exposes without
/// its prefix; `*` is the model named like the route.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Target {
    pub provider: String,
    pub model: String,
}

/// Raw config values (old `RawRouting`); `session_affinity` is now `Option` (unset = on).
#[derive(Default)]
pub struct RawRouting<'a> {
    pub strategy: Strategy,
    pub force_model_prefix: bool,
    pub session_affinity: Option<bool>,
    pub session_affinity_ttl: &'a str,
    pub session_affinity_subagents: Option<bool>,
    pub request_retry: i64,
    pub max_retry_credentials: i64,
    pub max_retry_interval: i64,
    pub disable_cooling: bool,
    pub save_cooldown_status: bool,
    pub transient_error_cooldown_seconds: i64,
    pub max_trusted_cooldown: &'a str,
}

/// What an unset or blank `routing.strategy` means.
pub const DEFAULT_STRATEGY: &str = "random";

/// `routing.strategy` in any case, unset or blank being random. Any other word is refused,
/// so that a mistyped one does not silently choose accounts another way.
pub(crate) fn strategy(raw: &str) -> anyhow::Result<Strategy> {
    Ok(match raw.trim().to_ascii_lowercase().as_str() {
        "" | DEFAULT_STRATEGY => Strategy::Random,
        "round-robin" => Strategy::RoundRobin,
        "fill-first" => Strategy::FillFirst,
        "weighted-round-robin" => Strategy::WeightedRoundRobin,
        "soonest-reset" => Strategy::SoonestReset,
        _ => {
            let error = anyhow::anyhow!(
                "routing.strategy must be random, round-robin, fill-first, weighted-round-robin or soonest-reset"
            );
            return Err(ValidationPath::at(error, "/routing/strategy".to_owned()));
        }
    })
}

/// Old `normalize`. Changes: an unset `session-affinity` is on. The subagents setting is kept
/// as configured (unset = true), independent of ordinary affinity.
pub fn normalize(raw: RawRouting<'_>) -> Routing {
    let ttl = parse_duration(raw.session_affinity_ttl.trim())
        .filter(|d| *d > 0)
        .map(|n| Duration::from_nanos(n as u64).max(Duration::from_secs(1)))
        .unwrap_or(Duration::from_secs(3600));
    let session_affinity = raw.session_affinity.unwrap_or(true);
    let mut warnings = Vec::new();
    Routing {
        strategy: raw.strategy,
        force_model_prefix: raw.force_model_prefix,
        session_affinity,
        session_affinity_ttl: ttl,
        // Review fix: the configured value, independent of ordinary affinity. Old formula
        // `!session_affinity || subagents.unwrap_or(true)`: with ordinary affinity off nothing
        // read it; the always-sticky `load-balancers` routes do.
        session_affinity_subagents: raw.session_affinity_subagents.unwrap_or(true),
        request_retry: raw.request_retry.max(0) as usize,
        max_retry_credentials: raw.max_retry_credentials.max(0) as usize,
        max_retry_interval: Duration::from_secs(raw.max_retry_interval.max(0) as u64),
        disable_cooling: raw.disable_cooling,
        save_cooldown_status: raw.save_cooldown_status,
        transient_error_cooldown_seconds: raw.transient_error_cooldown_seconds,
        max_trusted_cooldown: trusted_cooldown(raw.max_trusted_cooldown, &mut warnings),
        providers: Providers::default(),
        warnings,
    }
}

pub const DEFAULT_TRUSTED_COOLDOWN: Duration = Duration::from_secs(3600);

/// `max-trusted-cooldown`: a Go duration (`"90m"`) or a bare number of seconds. Empty
/// means the one-hour default and zero or negative turns the bound off; a positive value
/// is at least Go's 10 s quota floor. An unreadable value keeps the default and adds a
/// warning (old: logged once per value; there is no reload here, so once).
fn trusted_cooldown(raw: &str, warnings: &mut Vec<String>) -> Duration {
    let raw = raw.trim();
    if raw.is_empty() {
        return DEFAULT_TRUSTED_COOLDOWN;
    }
    let nanos = match raw.parse::<i64>() {
        Ok(seconds) => seconds.saturating_mul(1_000_000_000),
        Err(_) => match parse_duration(raw) {
            Some(nanos) => nanos,
            None => {
                warnings.push(format!(
                    "routing.cooldown.max-trusted-cooldown {raw:?} is not a duration (\"90m\") or a \
                     number of seconds; using 1h"
                ));
                return DEFAULT_TRUSTED_COOLDOWN;
            }
        },
    };
    match nanos {
        ..=0 => Duration::ZERO,
        n => Duration::from_nanos(n as u64).max(Duration::from_secs(10)),
    }
}

/// Whether `max-trusted-cooldown` is read as written rather than left at its default.
pub(crate) fn readable_cooldown(raw: &str) -> bool {
    let mut warnings = Vec::new();
    trusted_cooldown(raw, &mut warnings);
    warnings.is_empty()
}

/// Old `provider_policy::parse`: `exclude` and `order` of a `providers` block, and the
/// selectors `order` lists twice (their first tier applies). Selector matching is
/// case-insensitive (Go `EqualFold`), applied by ck-data-control; here a repeat is found
/// with [`eq_fold`].
pub fn parse_providers(v: &Value) -> (Vec<String>, Vec<Vec<String>>, Vec<String>) {
    let words = |v: &Value| -> Vec<String> {
        let one = std::slice::from_ref(v);
        let list = match v {
            Value::Sequence(list) => list.as_slice(),
            Value::Null => &[],
            _ => one,
        };
        list.iter()
            .filter_map(|s| s.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
            .collect()
    };
    let (mut seen, mut repeated): (Vec<String>, Vec<String>) = Default::default();
    let mut order = Vec::new();
    for item in v.get("order").and_then(Value::as_sequence).into_iter().flatten() {
        let mut tier = words(item);
        tier.retain(|s| {
            if seen.iter().any(|o| eq_fold(o, s)) {
                repeated.push(s.clone());
                return false;
            }
            seen.push(s.clone());
            true
        });
        if !tier.is_empty() {
            order.push(tier);
        }
    }
    (words(v.get("exclude").unwrap_or(&Value::Null)), order, repeated)
}

/// Go `strings.EqualFold`: Unicode simple case folding over Go's own tables
/// ([`crate::gostr::GoStr::go_eq_fold`]).
pub fn eq_fold(a: &str, b: &str) -> bool {
    a.go_eq_fold(b)
}

fn bool_at(root: &Mapping, path: &str) -> anyhow::Result<Option<bool>> {
    match lookup(root, path) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => bail!("{path} must be a boolean"),
    }
}

fn int_at(root: &Mapping, path: &str) -> anyhow::Result<i64> {
    match lookup(root, path) {
        None | Some(Value::Null) => Ok(0),
        Some(v) => v.as_i64().with_context(|| format!("{path} must be an integer")),
    }
}

fn string_at(root: &Mapping, path: &str) -> String {
    lookup(root, path).map(go_string).unwrap_or_default()
}

/// Reads `routing` from the decoded document, which the schema has already type-checked.
/// `session-affinity` and `session-affinity-subagents` are read with their presence: unset
/// means on.
pub(crate) fn read(document: &Value) -> anyhow::Result<Routing> {
    let root = document.as_mapping().expect("the document is a mapping");
    let strategy = strategy(&string_at(root, "routing.strategy"))?;
    let ttl = string_at(root, "routing.session-affinity-ttl");
    let trusted = string_at(root, "routing.cooldown.max-trusted-cooldown");
    let mut routing = normalize(RawRouting {
        strategy,
        force_model_prefix: bool_at(root, "routing.force-model-prefix")?.unwrap_or(false),
        session_affinity: bool_at(root, "routing.session-affinity")?,
        session_affinity_ttl: &ttl,
        session_affinity_subagents: bool_at(root, "routing.session-affinity-subagents")?,
        request_retry: int_at(root, "routing.retry.request-retry")?,
        max_retry_credentials: int_at(root, "routing.retry.max-retry-credentials")?,
        max_retry_interval: int_at(root, "routing.retry.max-retry-interval")?,
        disable_cooling: bool_at(root, "routing.cooldown.disable-cooling")?.unwrap_or(false),
        save_cooldown_status: bool_at(root, "routing.cooldown.save-cooldown-status")?.unwrap_or(false),
        transient_error_cooldown_seconds: int_at(root, "routing.cooldown.transient-error-cooldown-seconds")?,
        max_trusted_cooldown: &trusted,
    });
    if let Some(block) = lookup(root, "routing.providers") {
        // A selector listed twice is reported with the other selector problems
        // (ck-provider `candidate::problems`, old `Providers::problems`).
        let (exclude, order, _) = parse_providers(block);
        routing.providers = Providers { exclude, order };
    }
    Ok(routing)
}

/// The `openai-compatibility` entries a load-balancer target may name: the entries with a
/// `base-url` (old `openai_compat` skips the others), by name (an unnamed entry is
/// `openai-compatibility`), each with the model ids it exposes without its prefix: each
/// model's alias, else its name (old `compat_models` ids before `apply_prefix`).
fn compat_entries(root: &Mapping) -> Vec<(String, Vec<String>)> {
    let Some(Value::Sequence(entries)) = lookup(root, "api-keys.openai-compatibility") else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(Value::as_mapping)
        .filter(|e| !e.get("base-url").map(go_string).unwrap_or_default().trim().is_empty())
        .map(|e| {
            let name = e.get("name").map(go_string).unwrap_or_default().trim().to_owned();
            let name = if name.is_empty() {
                "openai-compatibility".to_owned()
            } else {
                name
            };
            let models = match e.get("models") {
                Some(Value::Sequence(models)) => models
                    .iter()
                    .filter_map(Value::as_mapping)
                    .map(|m| {
                        let alias = m.get("alias").map(go_string).unwrap_or_default();
                        if alias.trim().is_empty() {
                            m.get("name").map(go_string).unwrap_or_default().trim().to_owned()
                        } else {
                            alias.trim().to_owned()
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            };
            (name, models)
        })
        .collect()
}

fn reject_router_name(root: &Mapping, name: &str, at: &str, pointer: &str) -> anyhow::Result<()> {
    let routers = lookup(root, "model-routers").and_then(Value::as_sequence);
    for (i, router) in routers.into_iter().flatten().enumerate() {
        if router
            .get("name")
            .is_some_and(|other| eq_fold(go_string(other).trim(), name))
        {
            return Err(ValidationPath::message(
                format!("{pointer}/name"),
                format!("{at}.name {name:?} conflicts with model-routers[{i}].name"),
            ));
        }
    }
    Ok(())
}

fn thinking(model: &str) -> bool {
    model.ends_with(')') && model.contains('(')
}

/// Target `j` of the load balancer `name` at `at`, whose targets so far are `before`.
fn read_target(
    item: &Value,
    at: &str,
    j: usize,
    name: &str,
    entries: &[(String, Vec<String>)],
    before: &[Target],
) -> anyhow::Result<Target> {
    let tat = format!("{at}.targets[{j}]");
    let Value::String(text) = item else {
        bail!("{tat} must be <provider>/<model>");
    };
    let text = text.trim();
    let Some((provider, model)) = text.split_once('/').map(|(p, m)| (p.trim(), m.trim())) else {
        bail!("{tat} {text:?} must be <provider>/<model>");
    };
    if provider.is_empty() || model.is_empty() || provider == "*" || thinking(model) {
        bail!("{tat} {text:?} must be <provider>/<model> with a named provider and no thinking suffix");
    }
    let model = if model == "*" { name } else { model };
    let named: Vec<&(String, Vec<String>)> = entries.iter().filter(|(n, _)| eq_fold(n, provider)).collect();
    if named.is_empty() {
        bail!("{tat}: no openai-compatibility entry is named {provider:?}");
    }
    if !named.iter().any(|(_, models)| models.iter().any(|m| m == model)) {
        bail!("{tat}: {provider:?} has no model {model:?}");
    }
    if before.iter().any(|x| eq_fold(&x.provider, provider)) {
        bail!("{tat}: provider {provider:?} is already a target of {at}; a provider may be one tier only");
    }
    Ok(Target {
        provider: provider.to_owned(),
        model: model.to_owned(),
    })
}

/// Reads and validates `load-balancers` against the
/// `openai-compatibility` entries of the decoded document.
pub(crate) fn load_balancers(document: &Value) -> anyhow::Result<Vec<LoadBalancer>> {
    let root = document.as_mapping().expect("the document is a mapping");
    let items = match lookup(root, "load-balancers") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Sequence(items)) => items,
        Some(_) => {
            return Err(ValidationPath::message(
                "/load-balancers",
                "load-balancers must be a list",
            ));
        }
    };
    let entries = compat_entries(root);
    let mut out: Vec<LoadBalancer> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("load-balancers[{i}]");
        let pointer = format!("/load-balancers/{i}");
        let Value::Mapping(map) = item else {
            return Err(ValidationPath::message(pointer, format!("{at} must be a mapping")));
        };
        for key in map.keys() {
            let key = go_string(key);
            if key != "name" && key != "targets" {
                return Err(ValidationPath::message(
                    format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1")),
                    format!("{at}.{key} is not a load-balancer field (name, targets)"),
                ));
            }
        }
        let name = map.get("name").map(go_string).unwrap_or_default().trim().to_owned();
        if name.is_empty() || name.contains('/') || thinking(&name) {
            return Err(ValidationPath::message(
                format!("{pointer}/name"),
                format!("{at}.name must be a model name without '/' or a thinking suffix"),
            ));
        }
        if out.iter().any(|lb| eq_fold(&lb.name, &name)) {
            return Err(ValidationPath::message(
                format!("{pointer}/name"),
                format!("{at}.name {name:?} is used by another load-balancer"),
            ));
        }
        reject_router_name(root, &name, &at, &pointer)?;
        let raw = match map.get("targets") {
            Some(Value::Sequence(t)) if !t.is_empty() => t,
            _ => {
                return Err(ValidationPath::message(
                    format!("{pointer}/targets"),
                    format!("{at}.targets must be a non-empty list"),
                ));
            }
        };
        let mut targets: Vec<Target> = Vec::new();
        for (j, t) in raw.iter().enumerate() {
            // The path keeps the fault on this setting: alone, without the providers, the
            // setting fails for another reason.
            let target = read_target(t, &at, j, &name, &entries, &targets)
                .map_err(|error| ValidationPath::at(error, format!("{pointer}/targets/{j}")))?;
            targets.push(target);
        }
        out.push(LoadBalancer { name, targets });
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
