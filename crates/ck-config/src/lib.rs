//! `config.yaml` in the current (v8) layout (`server.port`, `access.api-keys`,
//! `oauth.auth-auto-refresh-workers`), decoded the way CLIProxyAPI v8 decodes it
//! (internal/config/config_v8.go, config_load.go). A root section the schema does not
//! know is an error, and so is a present section that is not a mapping, so
//! `access: null` is rejected instead of silently opening the proxy.

use std::path::PathBuf;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

use crate::gostr::GoStr;

mod binary;
pub mod config_diff;
mod control;
mod document;
pub mod go_url;
pub mod gostr;
mod gostr_tables;
pub mod metadata;
pub mod model_catalog;
mod realtime;
pub mod resources;
pub mod routing;
mod schema;
pub mod sensitive;
mod timestamp;
mod trusted;
mod upstream_timeouts;
mod validate;
pub mod wildcard;
pub use control::{ControlKey, entry_native_continuation};
pub use document::ConfigDocument;
pub use realtime::Realtime;
pub use schema::ValidationPath;
pub use schema::validate as validate_config_fields;
pub use schema::{coerce_typed_scalars, go_bool, go_int};
pub use timestamp::{AsJson, TAG as TIMESTAMP_TAG};
pub use upstream_timeouts::UpstreamTimeouts;

mod yaml;
use yaml::MERGE_NOT_MAPS;
pub use yaml::{config_value, expand_merges, parse_yaml, yaml_string, yaml_value};

pub use trusted::{TrustedProxies, go_trim_space};
pub use validate::{
    catalog_sources as validate_catalog_sources, go_is_abs, parse_duration, stream_bootstrap_timeout, usable_proxy,
};

/// The port a fresh volume's first start imports, and the management base URL's
/// fallback. The loader itself leaves an omitted port at 0.
pub const DEFAULT_PORT: u16 = 8317;

#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// Bind address. Empty binds all interfaces.
    pub host: String,
    /// 0 when omitted, like Go: the listener then gets an ephemeral port.
    pub port: u16,
    /// Client keys for the proxy API, trimmed and de-duplicated. Empty disables client auth.
    pub api_keys: Vec<String>,
    /// `server.trusted-proxies`, validated. Go applies it at startup only.
    pub trusted_proxies: Vec<String>,
    /// Empty after parsing. A server or CLI command sets it to the credential working
    /// directory of its database.
    pub auth_dir: PathBuf,
    pub routing: RoutingConfig,
    pub management: ManagementConfig,
    /// Presence-preserving v8 view, including fields not yet wired into executors.
    pub document: Value,
    /// `oauth.providers.*` leaf paths present in the source text (Go
    /// `Config.OAuthOnlyFields`, keyed by path). They apply to OAuth credentials only;
    /// see [`Config::for_api_key`].
    pub oauth_only: std::collections::BTreeSet<String>,
    /// Values derived from this snapshot, built on first use ([`Config::derived`]).
    pub derived: Derived,
    /// `access.control-keys`, the quota-limited client keys ([`control`]).
    pub control_keys: Vec<ControlKey>,
    /// `quota.directory` as written; set whenever control keys exist. The
    /// assembly layer resolves a relative path.
    pub quota_directory: Option<PathBuf>,
    /// The routing policy normalized from `routing` ([`routing`]).
    pub policy: routing::Routing,
    /// `load-balancers`, validated against the entries.
    pub load_balancers: Vec<routing::LoadBalancer>,
    /// `responses.native-continuation-exclude`, lowercased; see
    /// [`Config::native_allowed`].
    pub native_continuation_exclude: Vec<String>,
}

/// A per-snapshot cache of values computed from a [`Config`] (for example parsed payload
/// rules), one per type. Everyone holding the same snapshot shares them. A clone starts
/// empty and the cache never affects equality. Derive from configs that will not be
/// mutated afterwards; the runtime's published snapshots are immutable.
#[derive(Default)]
pub struct Derived(std::sync::Mutex<Vec<std::sync::Arc<dyn std::any::Any + Send + Sync>>>);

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
    /// `models.catalog`, `models.codex-catalog` and `models.devin-catalog` (Go
    /// `CatalogSources`); empty when unset.
    pub fn catalog_sources(&self) -> [String; 3] {
        ["catalog", "codex-catalog", "devin-catalog"].map(|name| {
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
        let lock = || self.derived.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
            .field("control_keys", &self.control_keys)
            .field("quota_directory", &self.quota_directory)
            .finish_non_exhaustive()
    }
}

/// yaml.v3 decodes any scalar into a Go `string` field; serde would reject numbers.
fn de_go_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(go_string(&Value::deserialize(d)?))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct RoutingConfig {
    #[serde(deserialize_with = "de_go_string")]
    pub strategy: String,
    pub force_model_prefix: bool,
    pub session_affinity: bool,
    #[serde(deserialize_with = "de_go_string")]
    pub session_affinity_ttl: String,
    pub session_affinity_subagents: Option<bool>,
    pub retry: RetryConfig,
    pub cooldown: CooldownConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct RetryConfig {
    pub request_retry: i64,
    pub max_retry_credentials: i64,
    pub max_retry_interval: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct CooldownConfig {
    pub disable_cooling: bool,
    pub save_cooldown_status: bool,
    pub transient_error_cooldown_seconds: i64,
    /// cooker only: the longest quota reset trusted at first, as a duration
    /// (`"1h"`) or seconds; empty means one hour, `0` trusts every reset (Go).
    #[serde(deserialize_with = "de_go_string", skip_serializing_if = "String::is_empty")]
    pub max_trusted_cooldown: String,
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
    #[serde(deserialize_with = "de_go_string", skip_serializing_if = "String::is_empty")]
    pub passkey_origin: String,
    #[serde(deserialize_with = "de_go_string")]
    pub secret_key: String,
    pub disable_control_panel: bool,
    pub disable_auto_update_panel: bool,
    #[serde(deserialize_with = "de_go_string")]
    pub panel_github_repository: String,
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

/// Which Go entry point [`decode`] follows.
#[derive(Clone, Copy, PartialEq)]
enum Decode {
    /// `LoadConfig`: the credential preflight (`validateCredentialWeightYAML`), then the
    /// typed decode.
    Load,
    /// `ParseConfigBytes`: as `Load`, with typed-decode errors wrapped as
    /// `parse config payload: ...` (Go wraps its `yaml.Unmarshal`).
    Payload,
}

/// The decoding part of [`Config::parse`]: the YAML, its layout and the setting types,
/// before the validators. Its errors name settings, not their values. The layout checks
/// come first, unwrapped, as in Go.
fn decode(text: &str, mode: Decode) -> anyhow::Result<(Mapping, ConfigDocument)> {
    let mut parsed = config_value(text)?;
    // Before the shape checks, as Go expands aliases first.
    expand_merges(&mut parsed)?;
    let root = match parsed {
        Value::Null if text.trim().is_empty() => Mapping::new(),
        Value::Mapping(m) => m,
        _ => bail!("config must be a mapping"),
    };
    validate_shape(&root)?;
    if let Some(e) = document::group_error(&root) {
        bail!(e);
    }
    let mut document = ConfigDocument::from_mapping(root.clone())?;
    document.coerce_typed_scalars();
    schema::validate(document.value(), false)
        .and_then(|()| validate::decoded(document.value()))
        .map_err(|e| {
            if mode == Decode::Payload {
                anyhow::anyhow!("parse config payload: {e}")
            } else {
                e
            }
        })?;
    Ok((root, document))
}

impl Config {
    /// Go `ParseConfigBytes`, as the v8 config writer reports it: [`Config::parse`] with
    /// typed-decode errors wrapped as `parse config payload: ...` (see [`decode`]).
    pub fn parse_payload(text: &str) -> anyhow::Result<Self> {
        Self::parse_as(text, Decode::Payload)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        Self::parse_as(text, Decode::Load)
    }

    fn parse_as(text: &str, mode: Decode) -> anyhow::Result<Self> {
        let (root, document) = decode(text, mode)?;
        let canonical = document.value().as_mapping().expect("document is a mapping");
        let routing = decode_section::<RoutingConfig>(canonical, "routing")?;
        let mut routing = routing;
        routing.retry.max_retry_credentials = routing.retry.max_retry_credentials.max(0);
        validate::allowed_hosts(canonical.get("management"))?;
        validate::requests_proxy(canonical.get("requests"))?;
        validate::passkey_origin(canonical.get("management"))?;
        let management = decode_section::<ManagementConfig>(canonical, "management")?;
        let host = string_or_empty(lookup(&root, "server.host"), "server.host")?;
        let port = match lookup(&root, "server.port") {
            None | Some(Value::Null) => 0,
            // yaml.v3 truncates a float into Go's int port.
            Some(v) => go_int(v)
                .and_then(|p| u16::try_from(p).ok())
                .context("server.port must be an integer port number")?,
        };
        let api_keys = match lookup(&root, "access.api-keys") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Sequence(seq)) => seq
                .iter()
                .map(|k| {
                    k.as_str()
                        .map(str::to_owned)
                        .context("access.api-keys must be a list of strings")
                })
                .collect::<anyhow::Result<_>>()?,
            Some(_) => bail!("access.api-keys must be a list of strings"),
        };
        let trusted_proxies: Vec<String> = match lookup(canonical, "server.trusted-proxies") {
            Some(Value::Sequence(seq)) => seq.iter().map(go_string).collect(),
            _ => Vec::new(),
        };
        trusted::validate(&trusted_proxies)?;
        validate::go_custom(document.value())?;
        realtime::Realtime::read(document.value().get("realtime"))?;
        upstream_timeouts::UpstreamTimeouts::read(document.value())?;
        let oauth_only = schema::oauth_only_paths(&Value::Mapping(root.clone()));
        validate::client_keys(&api_keys)?;
        let api_keys: Vec<String> = (api_keys.iter().map(|key| key.trim().to_owned()))
            .filter(|key| !key.is_empty())
            .collect();
        let control_keys = control::control_keys(&root, &api_keys)?;
        let quota_directory = control::quota_directory(&root, &control_keys)?;
        let policy = routing::read(document.value())?;
        let load_balancers = routing::load_balancers(document.value())?;
        let native_continuation_exclude = control::native_continuation_exclude(document.value())?;
        Ok(Config {
            host,
            port,
            api_keys,
            trusted_proxies,
            auth_dir: PathBuf::new(),
            routing,
            management,
            document: document.into_value(),
            oauth_only,
            derived: Derived::default(),
            control_keys,
            quota_directory,
            policy,
            load_balancers,
            native_continuation_exclude,
        })
    }

    /// `server.max-request-body-bytes`, Go
    /// `SDKConfig.MaxRequestBodyBytes`: the request body limit in bytes. `None` when
    /// omitted or not positive, which disables it (Go's default 0).
    pub fn max_request_body_bytes(&self) -> Option<u64> {
        let value = self.document.get("server")?.get("max-request-body-bytes")?;
        u64::try_from(go_int(value)?).ok().filter(|&n| n > 0)
    }

    /// Go `Config.ForAPIKey`: the view an API-key credential sees, with the v8
    /// OAuth-only provider settings set to their typed zero. Borrowed when there are
    /// none.
    pub fn for_api_key(&self) -> std::borrow::Cow<'_, Config> {
        if self.oauth_only.is_empty() {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut view = self.clone();
        for path in &self.oauth_only {
            schema::zero_at(&mut view.document, path);
        }
        view.oauth_only.clear();
        std::borrow::Cow::Owned(view)
    }
}

impl Config {
    /// Both client key lists are empty: anyone may call, as before. The assembly layer warns.
    pub fn open_access(&self) -> bool {
        self.api_keys.is_empty() && self.control_keys.is_empty()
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

// The accessors below are the older view that ck-data-control, ck-server's flow,
// ck-provider's candidates and cooker still read. A follow-up moves those callers to the
// fields above and deletes this block and the fragment reader.

/// The client keys ([`Config::access`]).
#[derive(Clone)]
pub struct Access {
    pub api_keys: Vec<String>,
    pub control_keys: Vec<ControlKey>,
}

/// `server` ([`Config::server`]).
#[derive(Clone, Debug)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub max_request_body_bytes: Option<u64>,
}

impl Config {
    pub fn access(&self) -> Access {
        Access {
            api_keys: self.api_keys.clone(),
            control_keys: self.control_keys.clone(),
        }
    }

    pub fn server(&self) -> Server {
        Server {
            host: self.host.clone(),
            port: self.port,
            max_request_body_bytes: self.max_request_body_bytes(),
        }
    }

    pub fn routing(&self) -> &routing::Routing {
        &self.policy
    }

    pub fn load_balancers(&self) -> &[routing::LoadBalancer] {
        &self.load_balancers
    }

    pub fn quota_directory(&self) -> Option<&std::path::Path> {
        self.quota_directory.as_deref()
    }
}

/// `routing` and `load-balancers` of a config text.
pub fn routing(text: &str) -> anyhow::Result<(routing::Routing, Vec<routing::LoadBalancer>)> {
    let cfg = Config::parse(text)?;
    Ok((cfg.policy, cfg.load_balancers))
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

// Go YAML decoding null into a non-pointer field leaves its zero/default value.
// Omit nulls when decoding the typed runtime view; the document keeps them intact.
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

/// A YAML scalar decoded into a Go `string` field (yaml.v3 accepts numbers/bools).
pub fn go_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn string_or_empty(value: Option<&Value>, name: &str) -> anyhow::Result<String> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        // yaml.v3 decodes any scalar into a Go string field as its text.
        Some(v @ (Value::Number(_) | Value::Bool(_))) => Ok(go_string(v)),
        Some(_) => bail!("{name} must be a string"),
    }
}

#[cfg(test)]
mod control_tests;

#[cfg(test)]
mod startup_tests;

#[cfg(test)]
mod tests;
