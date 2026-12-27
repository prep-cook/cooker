//! Runtime credentials derived from `config.yaml` API keys and `auth-dir` files, the
//! way Go's watcher synthesizers build them (internal/watcher/synthesizer/config.go,
//! file.go) after the loader's sanitizers (internal/config/config_normalization.go).
//!
//! Go's `Auth` fields without a slot on [`Credential`] live in `attributes`:
//! `prefix` and `proxy_url`. The Rust scheduler also reads two metadata keys that
//! Go keeps elsewhere, so config-backed credentials carry them in metadata as well:
//! `excluded_models` (Go: comma-joined `attributes.excluded_models`) and
//! `model_aliases` (Go: the model registry). Config-backed metadata is never persisted.
//!
//! ponytail: the `models_hash`/`excluded_models_hash` change-detection attributes and
//! Kimi domain resolution are not reproduced; nothing in the management API exposes
//! them. Port them with the registry/Kimi executors.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ck_config::Config;
use serde_json::{Map, Value as Json};
use serde_yaml_ng::Value;
use sha2::{Digest, Sha256};

use crate::credential::{Credential, Source};
use crate::gostr::GoStr;

mod decode;
use decode::*;
mod synthesize;
use synthesize::*;
pub use synthesize::{
    KeyLocation, config_key_location, entry_names, excluded_models_from_metadata, from_config, openai_compat_provider,
    synthesize,
};
mod compat;
use compat::*;
pub use compat::{ApiKeyEntry, api_key_config_proxy, api_key_entries, openai_compat_names, resolve_api_key_entry};
mod file;
use file::*;
pub use file::{from_file, normalize_document, normalize_metadata, parse_weight, upload_fallback};
mod oauth_meta;
pub use oauth_meta::oauth_excluded;
use oauth_meta::*;
mod auth_dir;
pub use auth_dir::{
    AuthScan, access_token_sha256, auth_index, from_auth_dir, load, read_regular, scan_auth_dir, scan_documents,
};

const WEIGHT_MAX: i64 = 1_000_000;

/// Credential writers normalize decimals, but a 64-bit integer must never pass through a float.
pub fn parse_document(bytes: &[u8]) -> Option<crate::json::GoValue> {
    crate::json::GoValue::decode(bytes, document_number)
}

pub(crate) fn document_number(raw: &[u8]) -> Option<String> {
    let literal = std::str::from_utf8(raw).ok()?;
    if literal.parse::<u64>().is_ok() || literal.parse::<i64>().is_ok() {
        return Some(literal.to_owned());
    }
    crate::json::json_float(literal.parse().ok()?)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Go `StableIDGenerator`: `kind:sha256(kind, \0part...)[:12]`, `-N` on collisions.
#[derive(Default)]
struct Ids(HashMap<String, usize>);

impl Ids {
    fn next(&mut self, kind: &str, parts: &[&str]) -> (String, String) {
        let mut hasher = Sha256::new();
        hasher.update(kind.as_bytes());
        for part in parts {
            hasher.update([0]);
            hasher.update(part.trim().as_bytes());
        }
        let mut short = hex(&hasher.finalize())[..12].to_owned();
        let index = self.0.entry(format!("{kind}:{short}")).or_insert(0);
        if *index > 0 {
            short = format!("{short}-{index}");
        }
        *index += 1;
        (format!("{kind}:{short}"), short)
    }
}

/// `strings.TrimSpace` decoding of a YAML scalar into a Go string field.
fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn int(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64)
}

fn boolean(v: Option<&Value>) -> Option<bool> {
    v.and_then(Value::as_bool)
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_sequence)
        .map(|s| s.iter().map(|v| text(Some(v))).collect())
        .unwrap_or_default()
}

/// Go `NormalizeHeaders` (trimmed, non-empty), kept sorted like `FormatSortedHeaders`.
fn headers(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(map) = v.and_then(Value::as_mapping) {
        for (k, v) in map {
            let (k, v) = (text(Some(k)).trim().to_owned(), text(Some(v)).trim().to_owned());
            if !k.is_empty() && !v.is_empty() {
                out.insert(k, v);
            }
        }
    }
    out
}

fn sorted_headers(h: &BTreeMap<String, String>) -> String {
    h.iter().map(|(k, v)| format!("{k}\0{v}\0")).collect()
}

/// Go `normalizeModelPrefix`.
pub fn normalize_prefix(prefix: &str) -> String {
    let p = prefix.trim().trim_matches('/');
    if p.contains('/') { String::new() } else { p.to_owned() }
}

/// Go `NormalizeExcludedModels`: lowercase, trimmed, de-duplicated, ordered.
pub fn normalize_excluded(models: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    models
        .iter()
        .map(|m| m.trim().go_lower())
        .filter(|m| !m.is_empty() && seen.insert(m.clone()))
        .collect()
}

/// One flattened API key after Go's `expandV8Groups` and the family sanitizer.
#[derive(Default, Clone)]
struct Key {
    index: usize,
    /// `(group, key)` position in `api-keys.<family>` of the v8 document.
    origin: (usize, usize),
    api_key: String,
    base_url: String,
    priority: i64,
    weight: Option<i64>,
    prefix: String,
    proxy_url: String,
    headers: BTreeMap<String, String>,
    excluded: Vec<String>,
    disable_cooling: Option<bool>,
    request_retry: Option<i64>,
    rules: Vec<Value>,
    models: Vec<(String, String)>,
    /// The `models` entries as configured (every field), for the registry.
    raw_models: Vec<Json>,
    websockets: bool,
    alpha_search: bool,
    disable_codex_cloaking: Option<bool>,
    rebuild_mid_system_message: bool,
    native_tool_search: bool,
    fingerprint_profile: String,
    /// `vertex-api-key` `interactions` (Go 2d5351b3): native Interactions routing.
    interactions: bool,
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "credentials_switch_tests.rs"]
mod switch_tests;
