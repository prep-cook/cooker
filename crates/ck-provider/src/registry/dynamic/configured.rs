use super::{ConfigModel, Credential, GoStr, candidates, is_api_key, openai_compat, preserve_suffix, suffix_of};

pub(super) struct ConfiguredWire<'a> {
    pub(super) model: &'a ConfigModel,
    pub(super) index: usize,
    pub(super) wire: String,
}

/// Go `lookupAPIKeyUpstreamModel` over the table `compileAPIKeyModelAliasForModels`
/// builds: each entry with both a name and an alias adds its alias, suffix-free alias,
/// name and suffix-free name under `strings.ToLower` keys, the first entry winning a key.
/// The requested model is looked up, then its suffix-free form.
fn api_key_table_wire<'a>(requested: &str, models: &'a [ConfigModel]) -> Option<ConfiguredWire<'a>> {
    let requested = requested.trim();
    let base = |s: &'_ str| -> String {
        let s = s.trim();
        match suffix_of(s) {
            Some(_) => s[..s.rfind('(').unwrap()].trim().go_lower(),
            None => s.go_lower(),
        }
    };
    let mut keys = vec![requested.go_lower()];
    let requested_base = base(requested);
    if !requested_base.is_empty() && requested_base != keys[0] {
        keys.push(requested_base);
    }
    keys.into_iter().filter(|k| !k.is_empty()).find_map(|key| {
        models.iter().enumerate().find_map(|(index, m)| {
            let (name, alias) = (m.name.trim(), m.alias.trim());
            if name.is_empty() || alias.is_empty() {
                return None;
            }
            [alias.go_lower(), base(alias), name.go_lower(), base(name)]
                .contains(&key)
                .then(|| ConfiguredWire {
                    index,
                    model: m,
                    wire: preserve_suffix(name, requested),
                })
        })
    })
}

pub(super) fn configured_wires<'a>(
    c: &Credential,
    requested: &str,
    models: &'a [ConfigModel],
) -> Vec<ConfiguredWire<'a>> {
    let mut pool = alias_pool(requested, models);
    // A non-empty compat pool wins; an API key otherwise tries its lowercase-keyed table
    // before the folded fallback. Keep the winning row with the wire for judge admission.
    if !openai_compat(c) || pool.is_empty() {
        if is_api_key(c)
            && let Some(selected) = api_key_table_wire(requested, models)
        {
            return vec![selected];
        }
        pool.truncate(1);
    }
    pool
}

/// Go `resolveModelAliasPoolFromConfigModels`.
fn alias_pool<'a>(requested: &str, models: &'a [ConfigModel]) -> Vec<ConfiguredWire<'a>> {
    for candidate in candidates(requested) {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (index, m) in models.iter().enumerate() {
            let (name, alias) = (m.name.trim(), m.alias.trim());
            if alias.is_empty() || !alias.go_eq_fold(&candidate) {
                continue;
            }
            let resolved = preserve_suffix(if name.is_empty() { &candidate } else { name }, requested);
            if !resolved.is_empty() && seen.insert(resolved.go_lower()) {
                out.push(ConfiguredWire {
                    index,
                    model: m,
                    wire: resolved,
                });
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    for candidate in candidates(requested) {
        if let Some((index, m)) = models
            .iter()
            .enumerate()
            .find(|(_, m)| !m.name.trim().is_empty() && m.name.trim().go_eq_fold(&candidate))
        {
            return vec![ConfiguredWire {
                index,
                model: m,
                wire: preserve_suffix(m.name.trim(), requested),
            }];
        }
    }
    Vec::new()
}
