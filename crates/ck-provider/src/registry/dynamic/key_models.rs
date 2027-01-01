//! Qualification of built-in models by a key's directory.

use std::collections::{HashMap, HashSet};

use super::{ProbedModels, Spec, apply_excluded, excluded_id};
use crate::model_probes::key_lists::gemini_chat;

pub(super) fn qualify(builtins: Vec<Spec>, answer: &ProbedModels, excluded: &[String]) -> Vec<Spec> {
    let exact: HashMap<_, _> = answer.listed.iter().map(|m| (m.id.as_str(), m)).collect();
    let claude = answer.provider == "claude";
    let gemini = answer.provider == "gemini";
    let mut alternate = HashMap::new();
    if claude {
        for row in &answer.listed {
            for name in [family(&row.id), claude_alias(&row.id)].into_iter().flatten() {
                alternate.entry(name).or_insert(row);
            }
        }
    }
    let mut models = Vec::new();
    for m in &builtins {
        let row = exact.get(m.id.as_str()).copied().or_else(|| {
            if !claude {
                return None;
            }
            alternate.get(m.id.as_str()).copied().or_else(|| {
                [claude_alias(&m.id), family(&m.id)]
                    .into_iter()
                    .flatten()
                    .find_map(|id| exact.get(id).copied())
            })
        });
        if answer.available.contains(&m.id) || row.is_some_and(|m| !excluded_id(excluded, &m.id)) {
            let mut m = m.clone();
            if let Some(row) = row.filter(|_| gemini) {
                m.supported_generation_methods
                    .clone_from(&row.supported_generation_methods);
            }
            models.push(m);
        }
    }

    let mut seen: HashSet<_> = models.iter().map(|m| m.id.clone()).collect();
    for row in &answer.listed {
        let blocked_snapshot = claude
            && CLAUDE_ALIASES
                .iter()
                .any(|(date, alias)| *alias == row.id && excluded_id(excluded, date));
        // The chat name filter applies only to additions, not to built-ins.
        if !blocked_snapshot && (!gemini || gemini_chat(&row.id)) && seen.insert(row.id.clone()) {
            models.push(row.clone());
        }
    }
    if claude {
        let aliases: Vec<_> = models
            .iter()
            .filter_map(|m| {
                let alias = claude_alias(&m.id)?;
                if excluded_id(excluded, &m.id) || !seen.insert(alias.into()) {
                    return None;
                }
                let mut alias_model = m.clone();
                alias_model.id = alias.into();
                Some(alias_model)
            })
            .collect();
        models.extend(aliases);
    }
    apply_excluded(models, excluded)
}

fn family(id: &str) -> Option<&str> {
    crate::registry::claude_family_ids(id).last().copied()
}

fn claude_alias(id: &str) -> Option<&'static str> {
    CLAUDE_ALIASES
        .iter()
        .find_map(|(snapshot, alias)| (*snapshot == id).then_some(*alias))
}

// A date alone does not establish a provider alias.
const CLAUDE_ALIASES: &[(&str, &str)] = &[
    ("claude-haiku-4-5-20251001", "claude-haiku-4-5"),
    ("claude-sonnet-4-5-20250929", "claude-sonnet-4-5"),
    ("claude-opus-4-5-20251101", "claude-opus-4-5"),
    ("claude-opus-4-1-20250805", "claude-opus-4-1"),
    ("claude-opus-4-20250514", "claude-opus-4-0"),
    ("claude-sonnet-4-20250514", "claude-sonnet-4-0"),
    ("claude-3-7-sonnet-20250219", "claude-3-7-sonnet-latest"),
    ("claude-3-5-haiku-20241022", "claude-3-5-haiku-latest"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_name_filter_does_not_remove_a_served_builtin() {
        let builtin = Spec {
            id: "gemini-flash-latest".into(),
            ..Default::default()
        };
        let listed = ["gemini-flash-latest", "gemini-pro-latest"].map(|id| Spec {
            id: id.into(),
            supported_generation_methods: vec!["generateContent".into()],
            ..Default::default()
        });
        let models = qualify(
            vec![builtin],
            &ProbedModels {
                provider: "gemini",
                listed: listed.to_vec(),
                ..Default::default()
            },
            &[],
        );
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gemini-flash-latest");
        assert_eq!(models[0].supported_generation_methods, ["generateContent"]);
    }
}
