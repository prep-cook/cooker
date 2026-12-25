//! Resolving a requested model name.

use super::*;

/// Result of resolving a route model for one credential (Go `OAuthModelAliasResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AliasResult {
    pub upstream: String,
    pub force_mapping: bool,
    pub original_alias: String,
}

pub(super) fn suffix_of(model: &str) -> Option<&str> {
    let open = model.rfind('(')?;
    model.ends_with(')').then(|| &model[open + 1..model.len() - 1])
}

pub(super) fn preserve_suffix(resolved: &str, requested: &str) -> String {
    let resolved = resolved.trim();
    if resolved.is_empty() || suffix_of(resolved).is_some() {
        return resolved.to_owned();
    }
    match suffix_of(requested.trim()) {
        Some(s) if !s.is_empty() => format!("{resolved}({s})"),
        _ => resolved.to_owned(),
    }
}

pub(super) fn candidates(requested: &str) -> Vec<String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Vec::new();
    }
    let base = match suffix_of(requested) {
        Some(_) => &requested[..requested.rfind('(').unwrap()],
        None => requested,
    };
    let mut out = vec![requested.to_owned()];
    if !base.is_empty() && base != requested {
        out.push(base.to_owned());
    }
    out
}

/// Go's alias resolution over `entries`: `matches(alias, candidate)` is `EqualFold` for
/// configured models and per-credential aliases, and `strings.ToLower` key equality for
/// the global OAuth alias table.
fn resolve_with<'a, I>(requested: &str, entries: I, matches: fn(&str, &str) -> bool) -> AliasResult
where
    I: Iterator<Item = (&'a str, &'a str, bool)> + Clone,
{
    let base = canonical_model(requested);
    for candidate in candidates(requested) {
        for (name, alias, force) in entries.clone() {
            let (name, alias) = (name.trim(), alias.trim());
            if name.is_empty() || alias.is_empty() || !matches(alias, &candidate) {
                continue;
            }
            if name.go_eq_fold(base) {
                if !force {
                    return AliasResult::default();
                }
                return AliasResult {
                    upstream: preserve_suffix(name, requested),
                    force_mapping: true,
                    original_alias: alias.to_owned(),
                };
            }
            return AliasResult {
                upstream: preserve_suffix(name, requested),
                force_mapping: force,
                original_alias: if force { alias.to_owned() } else { requested.to_owned() },
            };
        }
    }
    AliasResult::default()
}

pub(super) fn fold(a: &str, b: &str) -> bool {
    a.go_eq_fold(b)
}

fn same_lower(a: &str, b: &str) -> bool {
    a.go_lower() == b.go_lower()
}

/// Go `resolveOAuthModelAliasWithResult`: the credential's own aliases first, compared
/// with `EqualFold`, then the channel's global table, looked up by `strings.ToLower` key
/// (`resolveUpstreamModelFromAliasTable`), with no `EqualFold` fallback.
fn resolve_oauth(cfg_aliases: &HashMap<String, Vec<OAuthAlias>>, c: &Credential, requested: &str) -> AliasResult {
    let Some(channel) = alias_channel(c) else {
        return AliasResult::default();
    };
    fn entries(aliases: &[OAuthAlias]) -> impl Iterator<Item = (&str, &str, bool)> + Clone {
        aliases
            .iter()
            .map(|a| (a.name.as_str(), a.alias.as_str(), a.force_mapping))
    }
    let own = attribute_aliases(c);
    let r = resolve_with(requested, entries(&own), fold);
    if !r.upstream.is_empty() {
        return r;
    }
    let global = cfg_aliases.get(&channel).map(Vec::as_slice).unwrap_or_default();
    resolve_with(requested, entries(global), same_lower)
}

/// Go `rewriteModelForAuth`: drop the credential's `prefix/`.
pub fn strip_prefix<'a>(model: &'a str, c: &Credential) -> &'a str {
    let prefix = credential_prefix(c);
    if prefix.is_empty() || model.is_empty() {
        return model;
    }
    model.strip_prefix(&format!("{prefix}/")).unwrap_or(model)
}

/// Upstream model candidates for one credential (Go `executionModelCandidatesWithAlias`).
/// More than one candidate is an OpenAI-compatible alias pool, tried in order.
pub fn execution_models(
    cfg_aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    route_model: &str,
) -> (Vec<String>, AliasResult) {
    let (models, alias) = execution_model_rows(cfg_aliases, c, route_model);
    (models.into_iter().map(|(wire, _)| wire).collect(), alias)
}

/// Returns the original winning configured row only when its spelling equals the selection.
pub fn execution_model_rows(
    cfg_aliases: &HashMap<String, Vec<OAuthAlias>>,
    c: &Credential,
    route_model: &str,
) -> (Vec<(String, Option<usize>)>, AliasResult) {
    let requested = strip_prefix(route_model, c);
    let configured = is_api_key(c) || openai_compat(c);
    let models = config_models(c);
    let alias = if configured {
        if models.is_empty() {
            AliasResult {
                upstream: requested.to_owned(),
                ..AliasResult::default()
            }
        } else {
            let r = resolve_with(
                requested,
                models
                    .iter()
                    .map(|m| (m.name.as_str(), m.alias.as_str(), m.force_mapping)),
                fold,
            );
            if r.upstream.is_empty() {
                AliasResult {
                    upstream: requested.to_owned(),
                    ..AliasResult::default()
                }
            } else {
                r
            }
        }
    } else {
        resolve_oauth(cfg_aliases, c, requested)
    };
    let upstream = if configured || alias.upstream.is_empty() {
        requested.to_owned()
    } else {
        alias.upstream.clone()
    };
    if configured && !models.is_empty() {
        let wires = configured_wires(c, &upstream, &models);
        if !wires.is_empty() {
            return (
                wires
                    .into_iter()
                    .map(|selected| {
                        let row = (selected.model.name == selected.wire).then_some(selected.index);
                        (selected.wire, row)
                    })
                    .collect(),
                alias,
            );
        }
    }
    // Go `applyAPIKeyModelAliasWithRouting` returns an API key's unmatched model trimmed.
    let trimmed = upstream.trim();
    if is_api_key(c) && !trimmed.is_empty() {
        return (vec![(trimmed.to_owned(), None)], alias);
    }
    (vec![(upstream, None)], alias)
}

/// Go `selectionModelForAuth`: prefix stripped, OAuth alias applied. Cooldown state is
/// keyed by this when it equals the upstream model, else by the route model.
pub fn selection_model(cfg_aliases: &HashMap<String, Vec<OAuthAlias>>, c: &Credential, route_model: &str) -> String {
    let requested = strip_prefix(route_model, c);
    if is_api_key(c) || openai_compat(c) {
        return requested.to_owned();
    }
    let r = resolve_oauth(cfg_aliases, c, requested);
    if r.upstream.is_empty() {
        requested.to_owned()
    } else {
        r.upstream
    }
}

/// Go `stateModelForExecution`.
pub fn state_model(selection: &str, route_model: &str, upstream: &str, pooled: bool) -> String {
    if !selection.trim().is_empty() && canonical_model(selection) == canonical_model(upstream) {
        return upstream.trim().to_owned();
    }
    if pooled && !upstream.trim().is_empty() {
        return upstream.trim().to_owned();
    }
    if !route_model.trim().is_empty() {
        route_model.trim().to_owned()
    } else {
        upstream.trim().to_owned()
    }
}
