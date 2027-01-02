//! The configured rules that decide cooldowns and request-scoped errors.

use super::*;

use super::oauth_rules::decode_rules;

/// Configured cooling overrides and request-scoped error rules for OAuth credentials.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub disable_cooling: bool,
    pub compat_disable_cooling: Vec<(String, Option<bool>)>,
    pub oauth_request_scoped_errors: HashMap<String, Vec<ErrorRule>>,
    pub(crate) entry_names: HashMap<String, String>,
}

impl Rules {
    /// From `routing` and the config's OpenAI-compatibility entries.
    pub fn new(routing: &Routing, cfg: &ck_config::Config) -> Self {
        Self {
            disable_cooling: routing.disable_cooling,
            compat_disable_cooling: compat_cooling(cfg),
            oauth_request_scoped_errors: oauth_error_rules(cfg),
            entry_names: crate::credentials::entry_names(cfg),
        }
    }
}

/// Go `cfg.OpenAICompatibility` for cooling: enabled entries with a base URL (Go
/// `SanitizeOpenAICompatibility`), in config order, with their `disable-cooling`.
pub fn compat_cooling(cfg: &ck_config::Config) -> Vec<(String, Option<bool>)> {
    cfg.api_key_groups("openai-compatibility")
        .iter()
        .filter(|g| {
            g.get("base-url")
                .and_then(serde_yaml_ng::Value::as_str)
                .is_some_and(|b| !b.trim().is_empty())
                && g.get("disabled").and_then(serde_yaml_ng::Value::as_bool) != Some(true)
        })
        .map(|g| {
            (
                g.get("name")
                    .and_then(serde_yaml_ng::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                g.get("disable-cooling").and_then(serde_yaml_ng::Value::as_bool),
            )
        })
        .collect()
}

impl Rules {
    /// Go `quotaCooldownDisabledForAuthWithConfig`: the credential's `disable_cooling`
    /// metadata, then its OpenAI-compatibility entry's `disable-cooling`, then global.
    pub fn cooling_disabled(&self, c: &Credential) -> bool {
        boolean(c, "disable_cooling")
            .or_else(|| self.provider_cooling(c))
            .unwrap_or(self.disable_cooling)
    }

    /// Go `providerCoolingOverrideForAuth` with `resolveOpenAICompatConfig`: the first
    /// enabled entry (config order) named by the credential's `compat_name`,
    /// `provider_key` or provider.
    pub(super) fn provider_cooling(&self, c: &Credential) -> Option<bool> {
        let provider = c.provider.trim().go_lower();
        let attr = |k: &str| c.attributes.get(k).map(|v| v.trim()).unwrap_or_default();
        let (compat_name, mut provider_key) = (attr("compat_name"), attr("provider_key"));
        if provider.is_empty()
            || (provider_key.is_empty() && compat_name.is_empty() && provider != "openai-compatibility")
        {
            return None;
        }
        if provider_key.is_empty() {
            provider_key = &provider;
        }
        let candidates = [compat_name, provider_key, provider.as_str()];
        self.compat_disable_cooling
            .iter()
            .find(|(name, _)| candidates.iter().any(|c| !c.is_empty() && c.go_eq_fold(name)))
            .and_then(|(_, disable)| *disable)
    }

    pub fn error_action(&self, c: &Credential, error: &ExecError) -> Action {
        if error.scope == FailureScope::UpstreamClientBlock {
            return Action::default();
        }
        let can_cool = error.scope != FailureScope::ResponseDecode;
        let file_rules: Vec<_> = metadata(c, "request_scoped_errors")
            .and_then(Value::as_array)
            .into_iter()
            .flat_map(|raw| decode_rules(raw, false, |_, _| {}))
            .collect();
        let rules = if file_rules.is_empty() {
            oauth(c)
                .then(|| self.oauth_request_scoped_errors.get(&c.provider.trim().go_lower()))
                .flatten()
        } else {
            Some(&file_rules)
        };
        if let Some(rules) = rules {
            let body = crate::classify::rule_text(error);
            let status = i64::from(crate::classify::go_status(error));
            for rule in rules {
                if rule.status <= 0 || rule.status != status {
                    continue;
                }
                let matches = rule.r#match.iter().any(|s| !s.is_empty() && body.contains(s))
                    || rule
                        .match_regex
                        .iter()
                        .any(|s| !s.is_empty() && regex::Regex::new(s).is_ok_and(|re| re.is_match(&body)));
                if !matches {
                    continue;
                }
                let (stop, cooldown) = match rule.action.trim().to_ascii_lowercase().as_str() {
                    "stop" => (true, false),
                    "stop-and-cooldown" => (true, true),
                    "continue" => (false, false),
                    "continue-and-cooldown" => (false, true),
                    _ => continue,
                };
                let cooldown = cooldown && can_cool;
                return Action {
                    matched: true,
                    stop,
                    cooldown,
                    force_cooldown: cooldown,
                };
            }
        }
        let request = crate::classify::is_request_invalid(error);
        Action {
            matched: false,
            stop: request,
            cooldown: can_cool && !crate::classify::skips_cooldown(error),
            force_cooldown: false,
        }
    }
}
