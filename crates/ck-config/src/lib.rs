//! `config.yaml` in the current (v8) layout (`server.port`, `access.api-keys`,
//! `oauth.auth-auto-refresh-workers`). A root section the schema does not know is an error,
//! and so is a present section that is not a mapping, so `access: null` is rejected instead
//! of silently opening the proxy.

use std::path::PathBuf;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

use crate::gostr::GoStr;

mod client_keys;
pub mod config_diff;
mod document;
mod duration;
pub mod go_url;
pub mod gostr;
mod gostr_tables;
pub mod metadata;
pub mod model_catalog;
pub mod model_prices;
mod native_continuation;
mod realtime;
pub mod resources;
pub mod routing;
mod schema;
pub mod sensitive;
mod settings;
mod trusted;
mod upstream_timeouts;
mod validate;
pub mod wildcard;
mod yaml;
pub use client_keys::{ClientKey, KeyLimit, LimitAmount, Reset};
pub use document::ConfigDocument;
pub use duration::format_duration;
pub use native_continuation::entry_native_continuation;
pub use realtime::Realtime;
pub use schema::ValidationPath;
pub use schema::validate as validate_config_fields;
pub use settings::{
    Benchmarks, ClaudeHeaderDefaults, DEFAULT_BENCHMARK_URL, DEFAULT_PROFILER_ADDR, DEFAULT_SERVICE_TYPE,
    DEFAULT_SUBTYPES, DEFAULT_USAGE_RETENTION_SECONDS, DiscoveryConfig, IceServer, ImageGeneration, Logs, ModelRouter,
    PayloadRules, PoolSettings, RelayConfig, RouterModel, Tls, Usage,
};
pub use trusted::TrustedProxies;
pub use upstream_timeouts::UpstreamTimeouts;
pub use validate::{go_is_abs, parse_duration, parse_proxy_url, stream_bootstrap_timeout, usable_proxy};
pub use yaml::read_yaml;

/// An empty setting leaves the reminder date in the host's local zone.
pub fn claude_timezone(name: &str) -> anyhow::Result<Option<jiff::tz::TimeZone>> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(None);
    }
    match jiff::tz::TimeZone::get(name) {
        Ok(zone) if !zone.is_unknown() => Ok(Some(zone)),
        _ => bail!("Claude timezone must be an IANA time zone name"),
    }
}

/// The listen port when `server.port` is omitted.
pub const DEFAULT_PORT: u16 = 8317;

/// `observability.logs.error-logs-max-files` when unset or negative.
pub const DEFAULT_ERROR_LOG_FILES: usize = 10;

#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// Bind address. Empty binds all interfaces.
    pub host: String,
    /// [`DEFAULT_PORT`] when omitted. A written 0 lets the system choose a port.
    pub port: u16,
    /// `access.api-keys`. Empty disables client auth; a list of disabled or expired keys does not.
    pub client_keys: Vec<ClientKey>,
    /// Price rules of this snapshot, compiled before it can serve attempts.
    pub model_prices: model_prices::ModelPrices,
    /// Resource ids in document order, by API key family.
    pub provider_group_ids: std::collections::BTreeMap<String, Vec<String>>,
    /// `server.trusted-proxies`, validated. Go applies it at startup only.
    pub trusted_proxies: Vec<String>,
    /// Empty after parsing. A server or CLI command sets it to the credential working
    /// directory of its database.
    pub auth_dir: PathBuf,
    /// `routing`, with its defaults and limits applied.
    pub routing: routing::Routing,
    pub management: ManagementConfig,
    /// Presence-preserving v8 view, including fields not yet wired into executors.
    pub document: Value,
    /// `oauth.providers.*` leaf paths present in the source text (Go
    /// `Config.OAuthOnlyFields`, keyed by path). They apply to OAuth credentials only;
    /// see [`Config::for_api_key`].
    pub oauth_only: std::collections::BTreeSet<String>,
    /// Values derived from this snapshot, built on first use ([`Config::derived`]).
    pub derived: Derived,
    /// `load-balancers`, validated against the entries.
    pub load_balancers: Vec<routing::LoadBalancer>,
    /// `responses.native-continuation-exclude`, lowercased; see
    /// [`Config::native_allowed`].
    pub native_continuation_exclude: Vec<String>,
}

/// A per-snapshot cache of values computed from a [`Config`] (for example parsed payload
/// rules), one per type, and the view of [`Config::for_api_key`]. Everyone holding the same
/// snapshot shares them. A clone starts empty and the cache never affects equality. Derive
/// from configs that will not be mutated afterwards; the runtime's published snapshots are
/// immutable.
#[derive(Default)]
pub struct Derived {
    values: std::sync::Mutex<Vec<std::sync::Arc<dyn std::any::Any + Send + Sync>>>,
    api_key_view: std::sync::OnceLock<Box<Config>>,
}

impl Clone for Derived {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for Derived {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Derived {}

impl Config {
    /// The configured source of each catalog, empty when unset.
    pub fn catalog_sources(&self) -> [String; 4] {
        ["catalog", "codex-catalog", "devin-catalog", "prices"].map(|name| {
            self.document
                .get("models")
                .and_then(|models| models.get(name))
                .filter(|v| !v.is_null())
                .map(go_string)
                .unwrap_or_default()
        })
    }

    /// The value of type `T` derived from this snapshot, computing it with `init` on first
    /// use. Concurrent first uses may both compute; the first stored value wins.
    pub fn derived<T: std::any::Any + Send + Sync>(&self, init: impl FnOnce(&Config) -> T) -> std::sync::Arc<T> {
        let find = |slots: &[std::sync::Arc<dyn std::any::Any + Send + Sync>]| {
            slots.iter().find_map(|v| v.clone().downcast::<T>().ok())
        };
        let lock = || {
            self.derived
                .values
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some(found) = find(&lock()) {
            return found;
        }
        let value = std::sync::Arc::new(init(self));
        let mut slots = lock();
        if let Some(found) = find(&slots) {
            return found;
        }
        slots.push(value.clone());
        value
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("routing", &self.routing)
            .field("client_keys", &self.client_keys)
            .finish_non_exhaustive()
    }
}

// Do not derive Debug: the key must never appear in diagnostic output.
#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ManagementConfig {
    pub allow_remote: bool,
    /// cooker only: `name` or `name:port` of each web site that may call management and each
    /// host name it answers to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
    /// cooker only: the one address on which the dashboard signs in with passkeys, as a browser
    /// writes it in `Origin`. Empty turns them off.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub passkey_origin: String,
    pub secret_key: String,
    pub disable_control_panel: bool,
}

impl std::fmt::Debug for ManagementConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagementConfig")
            .field("allow_remote", &self.allow_remote)
            .field("disable_control_panel", &self.disable_control_panel)
            .finish_non_exhaustive()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::parse("{}").expect("empty mapping is valid")
    }
}

/// The decoding part of [`Config::parse`]: the YAML, its layout and the setting types,
/// before the validators. Its errors name settings, not their values.
fn decode(text: &str) -> anyhow::Result<ConfigDocument> {
    let root = match read_yaml(text)? {
        Value::Null if text.trim().is_empty() => Mapping::new(),
        Value::Mapping(m) => m,
        _ => bail!("config must be a mapping"),
    };
    validate_shape(&root)?;
    if let Some(e) = document::group_error(&root) {
        bail!(e);
    }
    let document = ConfigDocument::from_mapping(root)?;
    schema::validate(document.value(), false)?;
    validate::decoded(document.value())?;
    Ok(document)
}

impl Config {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let document = decode(text)?;
        let canonical = document.value().as_mapping().expect("document is a mapping");
        validate::allowed_hosts(canonical.get("management"))?;
        validate::requests_proxy(canonical.get("requests"))?;
        let zone = lookup(canonical, "upstream.claude.header-defaults.timezone").and_then(Value::as_str);
        claude_timezone(zone.unwrap_or_default())
            .map_err(|e| ValidationPath::at(e, "/upstream/claude/header-defaults/timezone".to_owned()))?;
        validate::passkey_origin(canonical.get("management"))?;
        validate::codex_bootstrap_timeout(canonical.get("upstream"))?;
        let management = decode_section::<ManagementConfig>(canonical, "management")?;
        let host = lookup(canonical, "server.host").map(go_string).unwrap_or_default();
        let port = match lookup(canonical, "server.port") {
            None | Some(Value::Null) => DEFAULT_PORT,
            Some(v) => v
                .as_i64()
                .and_then(|p| u16::try_from(p).ok())
                .context("server.port must be an integer port number")?,
        };
        let trusted_proxies: Vec<String> = match lookup(canonical, "server.trusted-proxies") {
            Some(Value::Sequence(seq)) => seq.iter().map(go_string).collect(),
            _ => Vec::new(),
        };
        trusted::validate(&trusted_proxies)?;
        validate::go_custom(document.value())?;
        realtime::Realtime::read(document.value().get("realtime"))?;
        upstream_timeouts::UpstreamTimeouts::read(document.value())?;
        let oauth_only = schema::oauth_only_paths(document.value());
        let client_keys = client_keys::client_keys(canonical)?;
        let routing = routing::read(document.value())?;
        let load_balancers = routing::load_balancers(document.value())?;
        let native_continuation_exclude = native_continuation::native_continuation_exclude(document.value())?;
        let config = Config {
            host,
            port,
            client_keys,
            model_prices: model_prices::ModelPrices::read(document.value())?,
            provider_group_ids: Default::default(),
            trusted_proxies,
            auth_dir: PathBuf::new(),
            routing,
            management,
            document: document.into_value(),
            oauth_only,
            derived: Derived::default(),
            load_balancers,
            native_continuation_exclude,
        };
        let tls = config.tls();
        if tls.enabled {
            for (field, path) in [("cert", tls.cert), ("key", tls.key)] {
                if path.is_empty() {
                    return Err(ValidationPath::at(
                        anyhow::anyhow!("server.tls.{field} must not be empty when TLS is enabled"),
                        format!("/server/tls/{field}"),
                    ));
                }
            }
        }
        Ok(config)
    }

    /// `server.max-request-body-bytes`, Go
    /// `SDKConfig.MaxRequestBodyBytes`: the request body limit in bytes. `None` when
    /// omitted or not positive, which disables it (Go's default 0).
    pub fn max_request_body_bytes(&self) -> Option<u64> {
        let value = self.document.get("server")?.get("max-request-body-bytes")?;
        u64::try_from(value.as_i64()?).ok().filter(|&n| n > 0)
    }

    /// The view an API-key credential sees, with the OAuth-only provider settings set to
    /// their typed zero: this config when there are none, else one view kept with the
    /// snapshot, which holds derived values of its own.
    pub fn for_api_key(&self) -> &Config {
        if self.oauth_only.is_empty() {
            return self;
        }
        self.derived.api_key_view.get_or_init(|| {
            let mut view = self.clone();
            for path in &self.oauth_only {
                schema::zero_at(&mut view.document, path);
            }
            view.oauth_only.clear();
            Box::new(view)
        })
    }
}

impl Config {
    /// No client key is configured: anyone may call. The assembly layer warns.
    pub fn open_access(&self) -> bool {
        self.client_keys.is_empty()
    }

    /// The host to listen on; empty means every interface. Without a client key and without a
    /// written `server.host` it is this computer only, unless `every_interface` is set.
    pub fn listen_host(&self, every_interface: bool) -> &str {
        let server = self.document.get("server");
        let written = server.and_then(|s| s.get("host")).is_some_and(|host| !host.is_null());
        if written || every_interface || !self.open_access() {
            &self.host
        } else {
            "127.0.0.1"
        }
    }

    /// Whether a target may use native continuation: its entry allows it (`entry`, from
    /// [`entry_native_continuation`]; true for targets without an entry setting) and no
    /// `responses.native-continuation-exclude` pattern matches its provider key, its real
    /// upstream model or `provider/model`, lowercased, by Go `matchWildcard`.
    pub fn native_allowed(&self, provider_key: &str, real_model: &str, entry: bool) -> bool {
        if !entry {
            return false;
        }
        let provider = provider_key.trim().go_lower();
        let model = real_model.trim().go_lower();
        let both = format!("{provider}/{model}");
        !self.native_continuation_exclude.iter().any(|pattern| {
            [&provider, &model, &both]
                .into_iter()
                .any(|value| wildcard::wildcard(pattern, value))
        })
    }
}

/// Go `looksLikeBcrypt`.
pub fn is_bcrypt(key: &str) -> bool {
    looks_like_bcrypt(key.as_bytes())
}

fn looks_like_bcrypt(key: &[u8]) -> bool {
    key.len() > 4 && [b"$2a$", b"$2b$", b"$2y$"].iter().any(|p| key.starts_with(*p))
}

fn decode_section<T: serde::de::DeserializeOwned + Default>(root: &Mapping, name: &str) -> anyhow::Result<T> {
    match lookup(root, name) {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => Ok(serde_yaml_ng::from_value(null_scalars_to_zero(value.clone()))?),
    }
}

// A null setting is an unset one in the typed view; the document keeps the null.
fn null_scalars_to_zero(mut value: Value) -> Value {
    if let Value::Mapping(ref mut map) = value {
        map.retain(|_, v| !v.is_null());
        for (_, v) in map {
            *v = null_scalars_to_zero(v.clone());
        }
    }
    value
}

fn validate_shape(root: &Mapping) -> anyhow::Result<()> {
    if let Some(e) = document::shape_error(root) {
        bail!(e);
    }
    if let Some(version) = lookup(root, "config-version")
        && version.as_u64() != Some(8)
    {
        bail!("unsupported config-version (expected 8)");
    }
    Ok(())
}

/// Value at a dotted path, or `None` when any segment is absent or a parent is not a
/// mapping. Present-but-null returns `Some(Value::Null)`.
fn lookup<'a>(root: &'a Mapping, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut cur = root.get(parts.next()?)?;
    for part in parts {
        cur = cur.as_mapping()?.get(part)?;
    }
    Some(cur)
}

/// The text of a scalar, such as a setting that takes a duration or a number of seconds;
/// empty for null, a list or a mapping.
pub fn go_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod client_key_tests;

#[cfg(test)]
mod startup_tests;

#[cfg(test)]
mod tests;
