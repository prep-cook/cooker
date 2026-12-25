//! The provider-level error rules of OAuth accounts, read from the config.

use std::collections::HashMap;

use super::ErrorRule;
use crate::gostr::GoStr;

/// `oauth.request-scoped-errors` by lowercased provider, sanitized like Go
/// `SanitizeOAuthRequestScopedErrors`: a rule without a status, a matcher or an action is
/// dropped, and so is a provider left without rules.
pub(super) fn oauth_error_rules(cfg: &ck_config::Config) -> HashMap<String, Vec<ErrorRule>> {
    use serde_yaml_ng::Value as Yaml;
    let channels = cfg
        .document
        .get("oauth")
        .and_then(|o| o.get("request-scoped-errors"))
        .and_then(Yaml::as_mapping);
    let mut out = HashMap::new();
    for (channel, list) in channels.into_iter().flatten() {
        let channel = channel.as_str().unwrap_or_default().trim().go_lower();
        let rules: Vec<ErrorRule> = list
            .as_sequence()
            .into_iter()
            .flatten()
            .filter_map(error_rule)
            .collect();
        if !channel.is_empty() && !rules.is_empty() {
            out.insert(channel, rules);
        }
    }
    out
}

fn error_rule(raw: &serde_yaml_ng::Value) -> Option<ErrorRule> {
    use serde_yaml_ng::Value as Yaml;
    let words = |key: &str| -> Vec<String> {
        raw.get(key)
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
            .filter(|s| !s.is_empty())
            .collect()
    };
    let rule = ErrorRule {
        status: raw.get("status").and_then(Yaml::as_i64).unwrap_or(0),
        r#match: words("match"),
        match_regex: words("match-regexr"),
        action: raw
            .get("action")
            .and_then(Yaml::as_str)
            .unwrap_or_default()
            .trim()
            .go_lower(),
    };
    let matcher = !(rule.r#match.is_empty() && rule.match_regex.is_empty());
    (rule.status > 0 && matcher && !rule.action.is_empty()).then_some(rule)
}
