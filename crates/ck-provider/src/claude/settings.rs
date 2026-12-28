//! The Claude slice of `config.yaml`, read from the presence-preserving document.
//!
//! The shared `upstream.claude` settings apply to OAuth and API-key credentials alike
//! (Go v8.0.35 52d5507d); their older spellings are already moved there.

use ck_config::gostr::GoStr;
use ck_config::{ClaudeHeaderDefaults, Config};
use serde_yaml_ng::Value;

/// One `claude-api-key` entry after group inheritance (Go `config.ClaudeKey`).
#[derive(Clone, Default)]
pub(crate) struct ClaudeKey {
    pub api_key: String,
    pub base_url: String,
    pub cloak: Option<Cloak>,
    pub fingerprint_profile: String,
    pub rebuild_mid_system_message: bool,
    pub native_tool_search: bool,
}

impl std::fmt::Debug for ClaudeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeKey")
            .field("api_key", &crate::redact::MASK)
            .field("base_url", &crate::redact::url(&self.base_url))
            .field("cloak", &self.cloak)
            .field("fingerprint_profile", &self.fingerprint_profile)
            .field("rebuild_mid_system_message", &self.rebuild_mid_system_message)
            .field("native_tool_search", &self.native_tool_search)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Cloak {
    pub mode: String,
    pub strict_mode: bool,
    pub sensitive_words: Vec<String>,
    pub cache_user_id: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    pub header_defaults: ClaudeHeaderDefaults,
    pub disable_cloak_mode: bool,
    pub model_level_cooling: bool,
    /// `upstream.claude.tool-search`: Codex client tool_search on Responses routes.
    pub tool_search: bool,
    pub keys: Vec<ClaudeKey>,
}

fn text(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or_default().to_owned()
}
fn flag(v: Option<&Value>) -> bool {
    v.and_then(Value::as_bool).unwrap_or(false)
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            keys: keys(cfg.api_key_groups("claude")),
            header_defaults: cfg.claude_header_defaults(),
            disable_cloak_mode: cfg.claude_disable_cloak_mode(),
            model_level_cooling: cfg.claude_model_level_cooling(),
            tool_search: cfg.claude_tool_search(),
        }
    }

    /// `resolveClaudeKeyConfig`: the config entry whose key (and base URL when both
    /// are set) matches the credential, case-insensitively.
    pub fn key_for(&self, api_key: &str, base_url: &str) -> Option<&ClaudeKey> {
        if api_key.is_empty() {
            return None;
        }
        self.keys.iter().find(|k| {
            k.api_key.trim().go_eq_fold(api_key)
                && (base_url.is_empty() || k.base_url.trim().is_empty() || k.base_url.trim().go_eq_fold(base_url))
        })
    }
}

/// `api-keys.claude[].keys[]` with the group's base-url inherited.
fn keys(groups: &[Value]) -> Vec<ClaudeKey> {
    let mut out = Vec::new();
    for group in groups {
        if flag(group.get("disabled")) {
            continue;
        }
        let group_base = text(group.get("base-url"));
        for key in group.get("keys").and_then(Value::as_sequence).into_iter().flatten() {
            let base = text(key.get("base-url"));
            let cloak = key.get("cloak").filter(|c| c.is_mapping()).map(|c| Cloak {
                mode: text(c.get("mode")),
                strict_mode: flag(c.get("strict-mode")),
                sensitive_words: c
                    .get("sensitive-words")
                    .and_then(Value::as_sequence)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                cache_user_id: c.get("cache-user-id").and_then(Value::as_bool),
            });
            out.push(ClaudeKey {
                api_key: text(key.get("api-key")),
                base_url: if base.is_empty() { group_base.clone() } else { base },
                cloak,
                fingerprint_profile: text(key.get("fingerprint-profile")),
                rebuild_mid_system_message: flag(key.get("rebuild-mid-system-message")),
                native_tool_search: flag(key.get("native-tool-search")),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_switched_off_group_gives_no_key_settings() {
        let text = "api-keys:\n  claude:\n    - {disabled: true, keys: [{api-key: fake-off}]}\n    \
                    - {keys: [{api-key: fake-on}]}\n";
        let settings = Settings::from_config(&Config::parse(text).unwrap());
        assert!(settings.key_for("fake-off", "").is_none());
        assert!(settings.key_for("fake-on", "").is_some());
    }
}
