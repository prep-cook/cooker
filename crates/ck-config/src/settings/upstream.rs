use std::time::Duration;

use serde_yaml_ng::{Mapping, Value};

use crate::Config;

use super::{sequence, trimmed};

#[derive(Debug, Clone, Default)]
pub struct ClaudeHeaderDefaults {
    pub user_agent: String,
    pub package_version: String,
    pub runtime_version: String,
    pub os: String,
    pub arch: String,
    pub timeout: String,
    pub timezone: String,
    pub stabilize_device_profile: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolSettings {
    /// The default: each connection closes after its response.
    Short,
    /// Per-credential keep-alive pools.
    Pooled {
        idle_timeout: Duration,
        max_idle_per_host: usize,
    },
}

fn strings(value: Option<&Value>) -> Vec<String> {
    sequence(value)
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

impl Config {
    pub(super) fn oauth_codex(&self) -> Option<&Value> {
        self.document.get("oauth")?.get("providers")?.get("codex")
    }

    /// Zero or less disables the timeout. Oversized values saturate at the duration limit.
    pub fn tls_handshake_timeout(&self) -> Option<Duration> {
        let seconds = self
            .document
            .get("requests")?
            .get("tls-handshake-timeout-seconds")?
            .as_i64()?;
        u64::try_from(seconds).ok().filter(|s| *s > 0).map(|s| match s {
            // Keep the bound within the signed nanosecond range.
            s if s > i64::MAX as u64 / 1_000_000_000 => Duration::from_nanos(i64::MAX as u64),
            s => Duration::from_secs(s),
        })
    }

    fn upstream_codex(&self) -> &Value {
        &self.document["upstream"]["codex"]
    }

    fn upstream_claude(&self) -> &Value {
        &self.document["upstream"]["claude"]
    }

    fn oauth_antigravity(&self) -> &Value {
        &self.document["oauth"]["providers"]["antigravity"]
    }

    pub fn codex_siwc_identifier(&self) -> &str {
        let identifier = trimmed(self.oauth_codex().and_then(|c| c.get("signin-with-chatgpt-identifier")));
        if identifier.is_empty() {
            "CLIProxyAPI"
        } else {
            identifier
        }
    }

    pub fn codex_keep_alive(&self) -> bool {
        self.oauth_codex()
            .and_then(|c| c.get("chatgpt-keep-alive"))
            .and_then(Value::as_bool)
            == Some(true)
    }

    pub fn codex_disable_cloaking(&self) -> bool {
        self.upstream_codex()["disable-codex-cloaking"].as_bool() == Some(true)
    }

    pub fn codex_bootstrap_buffering(&self) -> bool {
        self.upstream_codex()["stream-bootstrap-buffering"].as_bool() == Some(true)
    }

    pub fn codex_bootstrap_timeout(&self) -> Option<Duration> {
        let value = self.upstream_codex().get("stream-bootstrap-timeout")?;
        let seconds;
        let text = if let Some(value) = value.as_str() {
            value
        } else {
            seconds = value.as_i64()?.to_string();
            &seconds
        };
        crate::stream_bootstrap_timeout(text).flatten().filter(|d| !d.is_zero())
    }

    pub fn codex_model_level_cooling(&self) -> bool {
        self.upstream_codex()["model-level-cooling"].as_bool() == Some(true)
    }

    pub fn codex_header_defaults(&self) -> (&str, &str) {
        let headers = self.oauth_codex().and_then(|c| c.get("header-defaults"));
        let text = |key| trimmed(headers.and_then(|h| h.get(key)));
        (text("user-agent"), text("beta-features"))
    }

    pub fn codex_optimize_multi_agent(&self) -> bool {
        self.document["client"]["codex"]["optimize-multi-agent-v2"].as_bool() == Some(true)
    }

    pub fn codex_orphan_delegation(&self) -> bool {
        self.upstream_codex()["orphan-delegation-compatibility"].as_bool() == Some(true)
    }

    pub fn codex_enable_apply_patch(&self) -> bool {
        self.document["client"]["codex"]["enable-apply-patch"].as_bool() == Some(true)
    }

    pub fn image_base_model(&self) -> &str {
        trimmed(
            self.document
                .get("multimedia")
                .and_then(|m| m.get("gpt-image-2-base-model")),
        )
    }

    pub fn claude_header_defaults(&self) -> ClaudeHeaderDefaults {
        let headers = &self.upstream_claude()["header-defaults"];
        let text = |key| headers.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        ClaudeHeaderDefaults {
            user_agent: text("user-agent"),
            package_version: text("package-version"),
            runtime_version: text("runtime-version"),
            os: text("os"),
            arch: text("arch"),
            timeout: text("timeout"),
            timezone: text("timezone"),
            stabilize_device_profile: headers["stabilize-device-profile"].as_bool() == Some(true),
        }
    }

    pub fn claude_disable_cloak_mode(&self) -> bool {
        self.upstream_claude()["disable-claude-cloak-mode"].as_bool() == Some(true)
    }

    pub fn claude_model_level_cooling(&self) -> bool {
        self.upstream_claude()["model-level-cooling"].as_bool() == Some(true)
    }

    pub fn claude_tool_search(&self) -> bool {
        self.upstream_claude()["tool-search"].as_bool() == Some(true)
    }

    pub fn claude_disable_cloaking_model_list(&self) -> bool {
        self.upstream_claude()["disable-cloaking-model-list"].as_bool() == Some(true)
    }

    pub fn xai_inject_x_search(&self) -> bool {
        self.document["upstream"]["xai"]["inject-x-search"].as_bool() == Some(true)
    }

    /// Whether a request that ran out of quota is retried with credits.
    pub fn antigravity_credits(&self) -> bool {
        self.oauth_antigravity()["antigravity-credits"].as_bool() == Some(true)
    }

    /// Whether signatures are cached, and whether the bypass is strict.
    pub fn antigravity_signature_cache(&self) -> (bool, bool) {
        let section = self.oauth_antigravity();
        (
            section["signature-cache-enabled"].as_bool().unwrap_or(true),
            section["signature-bypass-strict"].as_bool().unwrap_or(false),
        )
    }

    pub fn antigravity_pool(&self) -> PoolSettings {
        let pool = &self.oauth_antigravity()["connection-pool"];
        if pool["enabled"].as_bool() != Some(true) {
            return PoolSettings::Short;
        }
        let default_timeout = Duration::from_secs(30);
        let mut idle_timeout = default_timeout;
        let raw = match &pool["idle-conn-timeout"] {
            Value::String(s) => s.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => String::new(),
        };
        if !raw.is_empty() {
            match crate::parse_duration(&raw) {
                None => tracing::warn!(
                    target: "ck_provider::antigravity",
                    "antigravity executor: invalid idle-conn-timeout {raw:?}, using default {}",
                    crate::format_duration(default_timeout)
                ),
                Some(nanos) if nanos <= 0 => return PoolSettings::Short,
                Some(nanos) => idle_timeout = Duration::from_nanos(nanos as u64).min(Duration::from_secs(210)),
            }
        }
        let max_idle_per_host = match pool["max-idle-conns-per-host"].as_i64() {
            Some(n) if n < 0 => return PoolSettings::Short,
            Some(n) if n as usize != 0 => (n as usize).min(100),
            _ => 2,
        };
        PoolSettings::Pooled {
            idle_timeout,
            max_idle_per_host,
        }
    }

    pub fn antigravity_sensitive_words(&self) -> Vec<String> {
        strings(self.oauth_antigravity().get("sensitive-words"))
    }

    pub fn devin_sensitive_words(&self) -> Vec<String> {
        strings(self.document["oauth"]["providers"]["devin"].get("sensitive-words"))
    }

    /// No relay may register while access is open.
    pub fn aistudio_relay_keys(&self) -> Vec<&str> {
        if self.open_access() {
            return Vec::new();
        }
        sequence(self.document["oauth"]["providers"]["aistudio"].get("relay-keys"))
            .iter()
            .filter_map(Value::as_str)
            .collect()
    }

    pub fn auto_quota(&self) -> bool {
        self.document["oauth"]["auto-quota"].as_bool().unwrap_or(true)
    }

    pub fn auth_auto_refresh_workers(&self) -> usize {
        self.document["oauth"]["auth-auto-refresh-workers"]
            .as_i64()
            .filter(|n| *n > 0)
            .map_or(16, |n| n as usize)
    }

    pub fn oauth_model_aliases(&self) -> Option<&Mapping> {
        self.document.get("oauth")?.get("model-alias")?.as_mapping()
    }

    pub fn oauth_excluded_models(&self) -> Option<&Mapping> {
        self.document.get("oauth")?.get("excluded-models")?.as_mapping()
    }

    pub fn oauth_error_rules(&self) -> Option<&Mapping> {
        self.document.get("oauth")?.get("request-scoped-errors")?.as_mapping()
    }

    /// The configured groups for one credential family, in document order.
    pub fn api_key_groups(&self, family: &str) -> &[Value] {
        sequence(self.document.get("api-keys").and_then(|keys| keys.get(family)))
    }
}
