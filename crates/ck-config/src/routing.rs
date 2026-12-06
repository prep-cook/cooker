// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/scheduler.rs (Strategy
// :19-29, Policy's routing fields :262-321, RawRouting :323-338, normalize :358-385,
// DEFAULT_TRUSTED_COOLDOWN and trusted_cooldown :387-421); crates/ck-core/src/config/validate.rs
// (parse_duration :193-277, now used from `crate::validate`); crates/ck-server/src/scheduling/provider_policy.rs (parse
// :27-58). New: `load-balancers` (slice-2-plan §4.2).
//! `routing` and `load-balancers` (slice-2-plan §4): the configured values only. The quota
//! side (`CoolingRules`) and the provider side (error rules, account switches) are built from
//! this view by their owners; ck-config depends on neither.

use std::time::Duration;

use anyhow::{Context, bail};
use serde_yaml_ng::{Mapping, Value};

use crate::gostr::GoStr;
use crate::validate::parse_duration;
use crate::{go_bool, go_int, go_string, lookup};

/// The configured in-tier strategy (old `Strategy` plus `Random`). ck-data-control maps it
/// exhaustively onto ck-quota's own `Strategy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Strategy {
    /// slice 2 (owner 2026-11-19): unset is random, uniform in the tier.
    #[default]
    Random,
    RoundRobin,
    FillFirst,
    WeightedRoundRobin,
    /// cooker addition (`soonest-reset`, alias `reset-first`).
    SoonestReset,
}

/// The routing view (old `Policy` without the cooldown policy of `CoolingRules` and the
/// error rules of ck-provider; slice-2-plan §2.1 `:262-321`).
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
    /// routing.session-affinity: slice 2 defaults it on when unset.
    pub session_affinity: bool,
    /// routing.session-affinity-ttl: duration string, default 1h.
    pub session_affinity_ttl: Duration,
    pub session_affinity_subagents: bool,
    /// routing.cooldown.save-cooldown-status (persistence is task 9.1).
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

/// One `load-balancers` entry (slice-2-plan §4.2): a public route whose tiers are its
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
    pub strategy: &'a str,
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

/// Old `normalize`. Changes (slice-2-plan §4.1): an unset or blank strategy and the new
/// `random` are `Random` (was `SoonestReset`); an unset `session-affinity` is on. The
/// subagents setting is kept as configured (unset = true), independent of ordinary affinity.
pub fn normalize(raw: RawRouting<'_>) -> Routing {
    let ttl = parse_duration(raw.session_affinity_ttl.trim())
        .filter(|d| *d > 0)
        .map(|n| Duration::from_nanos(n as u64).max(Duration::from_secs(1)))
        .unwrap_or(Duration::from_secs(3600));
    let session_affinity = raw.session_affinity.unwrap_or(true);
    let mut warnings = Vec::new();
    Routing {
        strategy: match raw.strategy.trim().to_ascii_lowercase().as_str() {
            "" | "random" => Strategy::Random,
            "weighted-round-robin" | "weightedroundrobin" | "wrr" => Strategy::WeightedRoundRobin,
            "fill-first" | "fillfirst" | "ff" => Strategy::FillFirst,
            "soonest-reset" | "soonestreset" | "reset-first" | "resetfirst" => Strategy::SoonestReset,
            _ => Strategy::RoundRobin,
        },
        force_model_prefix: raw.force_model_prefix,
        session_affinity,
        session_affinity_ttl: ttl,
        // Review fix: the configured value, independent of ordinary affinity. Old formula
        // `!session_affinity || subagents.unwrap_or(true)`: with ordinary affinity off nothing
        // read it; slice 2's always-sticky `load-balancers` routes do (§4.2).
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
/// ([`crate::gostr::GoStr::go_eq_fold`], 546ca49d `ck_core::gostr`).
pub fn eq_fold(a: &str, b: &str) -> bool {
    a.go_eq_fold(b)
}

/// A routing boolean: a YAML bool, or one of yaml.v3's YAML 1.1 spellings (546ca49d
/// schema.rs `coerce_typed_scalars`, ck-config `go_bool`); anything else is refused.
fn bool_at(root: &Mapping, path: &str) -> anyhow::Result<Option<bool>> {
    match lookup(root, path) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(v) => v
            .as_str()
            .and_then(go_bool)
            .map(Some)
            .with_context(|| format!("{path} must be a boolean")),
    }
}

fn int_at(root: &Mapping, path: &str) -> anyhow::Result<i64> {
    match lookup(root, path) {
        None | Some(Value::Null) => Ok(0),
        Some(v) => go_int(v).with_context(|| format!("{path} must be an integer")),
    }
}

fn string_at(root: &Mapping, path: &str) -> String {
    lookup(root, path).map(go_string).unwrap_or_default()
}

/// Reads `routing` (old `From<&RoutingConfig> for Policy`) from the decoded document,
/// which the schema has already type-checked and whose YAML 1.1 booleans
/// `coerce_typed_scalars` has already turned into booleans. `session-affinity` and
/// `session-affinity-subagents` are read with their presence: unset affinity means on
/// (design §3 2026-11-19), which the typed `RoutingConfig` cannot tell from false.
pub(crate) fn read(document: &Value) -> anyhow::Result<Routing> {
    let root = document.as_mapping().expect("the document is a mapping");
    let strategy = string_at(root, "routing.strategy");
    let ttl = string_at(root, "routing.session-affinity-ttl");
    let trusted = string_at(root, "routing.cooldown.max-trusted-cooldown");
    let mut routing = normalize(RawRouting {
        strategy: &strategy,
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

fn reject_router_name(root: &Mapping, name: &str, at: &str) -> anyhow::Result<()> {
    let routers = lookup(root, "model-routers").and_then(Value::as_sequence);
    for (i, router) in routers.into_iter().flatten().enumerate() {
        if router
            .get("name")
            .is_some_and(|other| eq_fold(go_string(other).trim(), name))
        {
            bail!("{at}.name {name:?} conflicts with model-routers[{i}].name");
        }
    }
    Ok(())
}

/// Reads and validates `load-balancers` (slice-2-plan §4.2, checks 1–7) against the
/// `openai-compatibility` entries of the decoded document.
pub(crate) fn load_balancers(document: &Value) -> anyhow::Result<Vec<LoadBalancer>> {
    let root = document.as_mapping().expect("the document is a mapping");
    let items = match lookup(root, "load-balancers") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Sequence(items)) => items,
        Some(_) => bail!("load-balancers must be a list"),
    };
    let entries = compat_entries(root);
    let thinking = |s: &str| s.ends_with(')') && s.contains('(');
    let mut out: Vec<LoadBalancer> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("load-balancers[{i}]");
        let Value::Mapping(map) = item else {
            bail!("{at} must be a mapping");
        };
        for key in map.keys() {
            let key = go_string(key);
            if key != "name" && key != "targets" {
                bail!("{at}.{key} is not a load-balancer field (name, targets)");
            }
        }
        let name = map.get("name").map(go_string).unwrap_or_default().trim().to_owned();
        if name.is_empty() || name.contains('/') || thinking(&name) {
            bail!("{at}.name must be a model name without '/' or a thinking suffix");
        }
        if out.iter().any(|lb| eq_fold(&lb.name, &name)) {
            bail!("{at}.name {name:?} is used by another load-balancer");
        }
        reject_router_name(root, &name, &at)?;
        let raw = match map.get("targets") {
            Some(Value::Sequence(t)) if !t.is_empty() => t,
            _ => bail!("{at}.targets must be a non-empty list"),
        };
        let mut targets: Vec<Target> = Vec::new();
        for (j, t) in raw.iter().enumerate() {
            let tat = format!("{at}.targets[{j}]");
            let text = match t {
                Value::String(s) => s.trim(),
                _ => bail!("{tat} must be <provider>/<model>"),
            };
            let Some((provider, model)) = text.split_once('/').map(|(p, m)| (p.trim(), m.trim())) else {
                bail!("{tat} {text:?} must be <provider>/<model>");
            };
            if provider.is_empty() || model.is_empty() || provider == "*" || thinking(model) {
                bail!("{tat} {text:?} must be <provider>/<model> with a named provider and no thinking suffix");
            }
            let model = if model == "*" { name.as_str() } else { model };
            let named: Vec<&(String, Vec<String>)> = entries.iter().filter(|(n, _)| eq_fold(n, provider)).collect();
            if named.is_empty() {
                bail!("{tat}: no openai-compatibility entry is named {provider:?}");
            }
            if !named.iter().any(|(_, models)| models.iter().any(|m| m == model)) {
                bail!("{tat}: {provider:?} has no model {model:?}");
            }
            if targets.iter().any(|x| eq_fold(&x.provider, provider)) {
                bail!("{tat}: provider {provider:?} is already a target of {at}; a provider may be one tier only");
            }
            targets.push(Target {
                provider: provider.to_owned(),
                model: model.to_owned(),
            });
        }
        out.push(LoadBalancer { name, targets });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Source: scheduler.rs:2215 (expected values changed, slice-2-plan §4.1).
    #[test]
    fn normalization_matches_go_runtime_not_example_config() {
        for (raw, expected) in [
            (" WRR ", Strategy::WeightedRoundRobin),
            ("weightedroundrobin", Strategy::WeightedRoundRobin),
            ("weighted-round-robin", Strategy::WeightedRoundRobin),
            (" FF", Strategy::FillFirst),
            ("fillfirst", Strategy::FillFirst),
            ("fill-first", Strategy::FillFirst),
            ("soonest-reset", Strategy::SoonestReset),
            (" Reset-First ", Strategy::SoonestReset),
            ("resetfirst", Strategy::SoonestReset),
            // slice 2 (owner 2026-11-19): unset is random; was SoonestReset.
            ("", Strategy::Random),
            (" ", Strategy::Random),
            (" Random ", Strategy::Random),
            ("round-robin", Strategy::RoundRobin),
            ("anything", Strategy::RoundRobin),
        ] {
            assert_eq!(
                normalize(RawRouting {
                    strategy: raw,
                    ..Default::default()
                })
                .strategy,
                expected
            );
        }
        for (ttl, seconds) in [
            ("", 3600),
            ("bad", 3600),
            ("-1h", 3600),
            ("0", 3600),
            ("0.5s", 1),
            ("0.0000000001s", 3600),
            ("1h30m", 5400),
            (" 2m ", 120),
        ] {
            assert_eq!(
                normalize(RawRouting {
                    session_affinity_ttl: ttl,
                    ..Default::default()
                })
                .session_affinity_ttl,
                Duration::from_secs(seconds),
                "{ttl}"
            );
        }
        let policy = normalize(RawRouting {
            request_retry: -1,
            max_retry_credentials: -5,
            max_retry_interval: -3,
            session_affinity_subagents: Some(false),
            ..Default::default()
        });
        assert_eq!(policy.request_retry, 0);
        assert_eq!(policy.max_retry_credentials, 0);
        assert_eq!(policy.max_retry_interval, Duration::ZERO);
        // slice 2: unset affinity is on, so an unset-affinity `subagents: false` now applies.
        assert!(!policy.session_affinity_subagents, "unset affinity is on");
        assert!(policy.session_affinity, "unset affinity is on");
        // Review fix (2026-11-19): was "ignored when affinity disabled" (forced true); the
        // configured false is kept for `load-balancers` routes, which stay sticky.
        assert!(
            !normalize(RawRouting {
                session_affinity: Some(false),
                session_affinity_subagents: Some(false),
                ..Default::default()
            })
            .session_affinity_subagents,
            "kept when ordinary affinity is disabled"
        );
        assert!(
            !normalize(RawRouting {
                session_affinity: Some(true),
                session_affinity_subagents: Some(false),
                ..Default::default()
            })
            .session_affinity_subagents
        );
        assert!(
            normalize(RawRouting {
                session_affinity: Some(true),
                ..Default::default()
            })
            .session_affinity_subagents
        );
    }

    // Source: scheduler.rs:2289.
    #[test]
    fn go_duration_decimal_compound_units_and_overflow() {
        for (raw, expected) in [
            ("1h2m3.4s", 3_723_400_000_000),
            (".5s", 500_000_000),
            ("+1.000000001s", 1_000_000_001),
            ("1.s", 1_000_000_000),
            ("1µs2μs3us", 6000),
            ("0.3333333333333333333h", 1_200_000_000_000),
            ("0.100000000000000000000h", 360_000_000_000),
            ("-9223372036854775808ns", i64::MIN),
            ("9223372036854775807ns", i64::MAX),
            ("0.9ns", 0),
        ] {
            assert_eq!(parse_duration(raw), Some(expected), "{raw}");
        }
        for raw in [
            "1d",
            ".s",
            "1",
            "1h 2m",
            "1s-2s",
            "1e3s",
            "9223372036854775808ns",
            "-9223372036854775809ns",
        ] {
            assert_eq!(parse_duration(raw), None, "{raw}");
        }
    }

    // Source: scheduler.rs:2445.
    #[test]
    fn max_trusted_cooldown_reads_durations_seconds_and_off() {
        let read = |raw| {
            normalize(RawRouting {
                max_trusted_cooldown: raw,
                ..Default::default()
            })
            .max_trusted_cooldown
        };
        assert_eq!(read(""), Duration::from_secs(3600));
        assert_eq!(read("90m"), Duration::from_secs(5400));
        assert_eq!(read("120"), Duration::from_secs(120));
        assert_eq!(read("0"), Duration::ZERO);
        assert_eq!(read("0s"), Duration::ZERO);
        assert_eq!(read("-5"), Duration::ZERO);
        for unreadable in ["soon", "1d", "false", "1.5"] {
            assert_eq!(read(unreadable), Duration::from_secs(3600), "{unreadable}");
        }
        assert_eq!(read("3"), Duration::from_secs(10), "clamped to Go's floor");
        assert_eq!(read("2s"), Duration::from_secs(10), "clamped to Go's floor");
    }

    // New (slice 2, §4.2 and §6.3): `load-balancers` validation (D7–D9) and the unset defaults.
    const ENTRIES: &str = "api-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: http://a/v1\n      models: [{name: model-a, alias: fast}, {name: other}]\n    - name: UP-B\n      prefix: team-b\n      base-url: http://b/v1\n      models: [{name: model-b, alias: fast}]\n    - name: up-c\n      models: [{name: fast}]\n    - base-url: http://d/v1\n      models: [{name: fast}]\n";

    fn lbs(lb: &str) -> anyhow::Result<Vec<LoadBalancer>> {
        let text = format!("{ENTRIES}{lb}");
        load_balancers(&serde_yaml_ng::from_str::<Value>(&text).unwrap())
    }

    fn lb_error(lb: &str) -> String {
        lbs(lb).unwrap_err().to_string()
    }

    #[test]
    fn load_balancers_parse_tiers_left_to_right() {
        let got = lbs("load-balancers:\n  - name: fast\n    targets: [up-a/*, up-b/fast, openai-compatibility/fast]\n  - name: other\n    targets: [up-a/other]\n").unwrap();
        assert_eq!(got.len(), 2);
        let tiers: Vec<(&str, &str)> = got[0]
            .targets
            .iter()
            .map(|t| (t.provider.as_str(), t.model.as_str()))
            .collect();
        // `*` is the route's own name; providers match entry names case-insensitively, and an
        // unnamed entry is `openai-compatibility`.
        assert_eq!(
            tiers,
            [("up-a", "fast"), ("up-b", "fast"), ("openai-compatibility", "fast")]
        );
        assert!(lbs("").unwrap().is_empty());
    }

    #[test]
    fn same_provider_in_two_targets_refuses_to_start() {
        let e = lb_error("load-balancers:\n  - name: fast\n    targets: [up-a/fast, UP-A/other]\n");
        assert!(
            e.contains("load-balancers[0].targets[1]") && e.contains("one tier only"),
            "{e}"
        );
        let e = lb_error("load-balancers:\n  - name: fast\n    targets: [up-a/fast, up-a/fast]\n");
        assert!(e.contains("one tier only"), "{e}");
    }

    #[test]
    fn load_balancer_shapes_and_targets_are_checked() {
        for (lb, want) in [
            ("load-balancers: {name: x}\n", "load-balancers must be a list"),
            ("load-balancers: [x]\n", "load-balancers[0] must be a mapping"),
            (
                "load-balancers: [{name: x, targets: [up-a/fast], order: []}]\n",
                "load-balancers[0].order is not",
            ),
            (
                "load-balancers: [{name: '', targets: [up-a/fast]}]\n",
                "load-balancers[0].name",
            ),
            (
                "load-balancers: [{name: a/b, targets: [up-a/fast]}]\n",
                "load-balancers[0].name",
            ),
            (
                "load-balancers: [{name: fast(high), targets: [up-a/fast]}]\n",
                "load-balancers[0].name",
            ),
            (
                "load-balancers: [{name: Fast, targets: [up-a/fast]}, {name: fast, targets: [up-a/fast]}]\n",
                "load-balancers[1].name",
            ),
            (
                "load-balancers: [{name: fast}]\n",
                "load-balancers[0].targets must be a non-empty list",
            ),
            (
                "load-balancers: [{name: fast, targets: []}]\n",
                "load-balancers[0].targets must be a non-empty list",
            ),
            (
                "load-balancers: [{name: fast, targets: [up-a]}]\n",
                "load-balancers[0].targets[0]",
            ),
            (
                "load-balancers: [{name: fast, targets: [{up-a: fast}]}]\n",
                "load-balancers[0].targets[0] must be <provider>/<model>",
            ),
            // Rule 5's own message, not a later rule's (`*` and `fast(high)` would otherwise
            // fail as an unknown entry or model).
            (
                "load-balancers: [{name: fast, targets: ['*/fast']}]\n",
                "load-balancers[0].targets[0] \"*/fast\" must be <provider>/<model> with a named provider",
            ),
            (
                "load-balancers: [{name: fast, targets: ['/fast']}]\n",
                "with a named provider and no thinking suffix",
            ),
            (
                "load-balancers: [{name: fast, targets: ['up-a/']}]\n",
                "with a named provider and no thinking suffix",
            ),
            (
                "load-balancers: [{name: fast, targets: ['up-a/fast(high)']}]\n",
                "with a named provider and no thinking suffix",
            ),
            (
                "load-balancers: [{name: fast, targets: [up-x/fast]}]\n",
                "no openai-compatibility entry",
            ),
            // `up-c` has no base-url: ignored like the old SanitizeOpenAICompatibility.
            (
                "load-balancers: [{name: fast, targets: [up-c/fast]}]\n",
                "no openai-compatibility entry",
            ),
            (
                "load-balancers: [{name: fast, targets: [up-b/model-b]}]\n",
                "has no model \"model-b\"",
            ),
            (
                "load-balancers: [{name: nope, targets: [up-a/*]}]\n",
                "has no model \"nope\"",
            ),
        ] {
            let e = lb_error(lb);
            assert!(e.contains(want), "{lb:?}: {e}");
        }
    }

    #[test]
    fn unset_routing_is_random_and_sticky() {
        let r = Routing::default();
        assert_eq!(r.strategy, Strategy::Random);
        assert!(r.session_affinity && r.session_affinity_subagents);
        let root: Value = serde_yaml_ng::from_str("routing:\n  strategy: anything\n  session-affinity: false\n  providers:\n    exclude: x\n    order: [[a, b], c, A]\n  cooldown:\n    max-trusted-cooldown: soon\n").unwrap();
        let r = read(&root).unwrap();
        assert_eq!(
            r.strategy,
            Strategy::RoundRobin,
            "an unknown strategy stays round-robin"
        );
        assert!(!r.session_affinity, "explicit false keeps the old behaviour");
        assert_eq!(r.providers.exclude, ["x"]);
        assert_eq!(
            r.providers.order,
            [vec!["a".to_owned(), "b".to_owned()], vec!["c".to_owned()]]
        );
        // The repeated `A` is reported with the selector problems (ck-provider
        // `candidate::problems`), not here.
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert_eq!(r.max_trusted_cooldown, DEFAULT_TRUSTED_COOLDOWN);
    }

    // Review fixes (2026-11-19, track S): Go `strings.EqualFold` is Unicode *simple* folding
    // (546ca49d `go_eq_fold`): ß is not s, İ is not i, ı is not I; K, k and the Kelvin
    // sign K are one orbit, as are Σ, σ and ς.
    #[test]
    fn eq_fold_is_go_simple_folding() {
        for (a, b) in [("ß", "s"), ("ß", "ss"), ("İ", "i"), ("ı", "I"), ("İ", "I"), ("ı", "i")] {
            assert!(!eq_fold(a, b), "{a} vs {b}");
            assert!(!eq_fold(b, a), "{b} vs {a}");
        }
        for (a, b) in [
            ("K", "k"),
            ("k", "\u{212A}"),
            ("K", "\u{212A}"),
            ("Σ", "ς"),
            ("σ", "ς"),
            ("Up-A", "up-a"),
        ] {
            assert!(eq_fold(a, b), "{a} vs {b}");
            assert!(eq_fold(b, a), "{b} vs {a}");
        }
    }

    #[test]
    fn load_balancer_targets_match_entry_names_by_simple_folding() {
        let entries = "api-keys:\n  openai-compatibility:\n    - name: ß\n      base-url: http://s/v1\n      models: [{name: fast}]\n    - name: İ\n      base-url: http://i/v1\n      models: [{name: fast}]\n    - name: ı\n      base-url: http://j/v1\n      models: [{name: fast}]\n    - name: K\n      base-url: http://k/v1\n      models: [{name: fast}]\n";
        let lbs = |lb: &str| {
            let text = format!("{entries}{lb}");
            load_balancers(&serde_yaml_ng::from_str::<Value>(&text).unwrap())
        };
        for target in ["s", "i", "I"] {
            let e = lbs(&format!("load-balancers: [{{name: fast, targets: [{target}/fast]}}]\n")).unwrap_err();
            assert!(e.to_string().contains("no openai-compatibility entry"), "{target}: {e}");
        }
        // The Kelvin sign names entry `K`, and `k` is then the same provider twice.
        let got = lbs("load-balancers: [{name: fast, targets: [\"\u{212A}/fast\"]}]\n").unwrap();
        assert_eq!(got[0].targets[0].provider, "\u{212A}");
        let e = lbs("load-balancers: [{name: fast, targets: [K/fast, \"\u{212A}/fast\"]}]\n").unwrap_err();
        assert!(e.to_string().contains("one tier only"), "{e}");
        // `ß` and `s`-like names are different providers, so both may be targets.
        assert!(lbs("load-balancers: [{name: fast, targets: [ß/fast, İ/fast, ı/fast]}]\n").is_ok());
    }

    // Review fixes: routing booleans take yaml.v3's YAML 1.1 spellings, as 546ca49d
    // `coerce_typed_scalars` (ck-config `go_bool`) did, with the same refusals.
    #[test]
    fn routing_booleans_take_the_yaml_1_1_spellings() {
        let read_text = |text: &str| read(&serde_yaml_ng::from_str::<Value>(text).unwrap());
        for (yes, no) in [
            ("yes", "no"),
            ("On", "Off"),
            ("Y", "n"),
            ("YES", "NO"),
            ("true", "false"),
        ] {
            let text = format!(
                "routing:\n  force-model-prefix: {yes}\n  session-affinity: {no}\n  session-affinity-subagents: {no}\n  cooldown:\n    disable-cooling: {yes}\n"
            );
            let r = read_text(&text).unwrap();
            assert!(
                r.force_model_prefix && !r.session_affinity && r.disable_cooling,
                "{yes}/{no}"
            );
            assert!(!r.session_affinity_subagents, "{yes}/{no}");
            let text = format!("routing:\n  session-affinity: {yes}\n  session-affinity-subagents: {yes}\n");
            let r = read_text(&text).unwrap();
            assert!(r.session_affinity && r.session_affinity_subagents, "{yes}");
        }
        for field in [
            "force-model-prefix",
            "session-affinity",
            "session-affinity-subagents",
            "cooldown.disable-cooling",
        ] {
            for bad in ["yEs", "'true'", "1", "[]"] {
                let text = match field.split_once('.') {
                    Some((section, key)) => format!("routing:\n  {section}:\n    {key}: {bad}\n"),
                    None => format!("routing:\n  {field}: {bad}\n"),
                };
                assert!(read_text(&text).is_err(), "{field}: {bad}");
            }
        }
    }

    // Review fixes: `session-affinity-subagents` keeps its configured value when ordinary
    // affinity is off, because `load-balancers` routes stay sticky and read it (§4.2).
    #[test]
    fn subagent_setting_survives_ordinary_affinity_off() {
        let r = normalize(RawRouting {
            session_affinity: Some(false),
            session_affinity_subagents: Some(false),
            ..Default::default()
        });
        assert!(!r.session_affinity && !r.session_affinity_subagents);
        let r = normalize(RawRouting {
            session_affinity: Some(false),
            ..Default::default()
        });
        assert!(r.session_affinity_subagents, "unset stays true");
    }
}
