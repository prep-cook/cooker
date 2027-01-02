//! The fields of a config and the type of each. `schema.json` is their source, edited by hand;
//! defaults and limits stand with the code that reads a setting.
use anyhow::{Context, bail};
use serde_json::Value as Schema;
use serde_yaml_ng::Value;
use std::sync::LazyLock;

static SCHEMA: LazyLock<Schema> =
    LazyLock::new(|| serde_json::from_str(include_str!("schema.json")).expect("schema.json is JSON"));

/// The failing schema position, independent of diagnostic text or submitted values.
#[derive(Debug)]
pub struct ValidationPath {
    pub pointer: String,
    message: String,
}

impl ValidationPath {
    pub(super) fn at(error: anyhow::Error, pointer: String) -> anyhow::Error {
        Self::message(pointer, error.to_string())
    }

    pub(super) fn message(pointer: impl Into<String>, message: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self {
            pointer: pointer.into(),
            message: message.into(),
        })
    }
}

impl std::fmt::Display for ValidationPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValidationPath {}

pub fn validate(value: &Value, reject_unknown: bool) -> anyhow::Result<()> {
    walk(value, &SCHEMA, "config", "", reject_unknown)
}

/// The scalar `schema` takes, on its own or in place of a mapping (`"or"`).
fn scalar(schema: &Schema) -> Option<&str> {
    schema.as_str().or_else(|| schema.get("or")?.as_str())
}

/// Every struct section reached through fields alone, as a dotted path, parents first.
pub(super) fn struct_paths() -> &'static [String] {
    fn walk(schema: &Schema, path: &str, out: &mut Vec<String>) {
        let schema = schema.get("optional").unwrap_or(schema);
        let Some(fields) = schema.get("fields").and_then(Schema::as_object) else {
            return;
        };
        if !path.is_empty() {
            out.push(path.to_owned());
        }
        for (name, field) in fields {
            let child = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}.{name}")
            };
            walk(field, &child, out);
        }
    }
    static PATHS: LazyLock<Vec<String>> = LazyLock::new(|| {
        let mut out = Vec::new();
        walk(&SCHEMA, "", &mut out);
        out
    });
    &PATHS
}

/// The provider families of `api-keys`, in schema order.
pub(super) fn api_key_families() -> impl Iterator<Item = &'static str> {
    SCHEMA
        .pointer("/fields/api-keys/fields")
        .and_then(Schema::as_object)
        .expect("schema.json has api-keys")
        .keys()
        .map(String::as_str)
}

fn walk(value: &Value, schema: &Schema, path: &str, pointer: &str, strict: bool) -> anyhow::Result<()> {
    walk_at(value, schema, path, pointer, strict).map_err(|error| {
        if error.downcast_ref::<ValidationPath>().is_some() {
            error
        } else {
            ValidationPath::at(error, pointer.to_owned())
        }
    })
}

/// Text that YAML reads as a number or a boolean is refused rather than turned back into
/// text: `12345` or `1e3` would not come back as it was written.
fn check_scalar(value: &Value, kind: &str, path: &str) -> anyhow::Result<()> {
    let valid = match kind {
        "opaque" => true,
        "string" if value.is_number() || value.is_bool() => {
            bail!("{path} is text: put its value in quotes")
        }
        "string" => value.is_string(),
        // A duration, or a whole number of seconds.
        "seconds" => value.is_string() || value.as_i64().is_some(),
        "bool" => value.is_bool(),
        "decimal" => value.is_number(),
        "int" | "port" => value.as_i64().is_some(), // Config bounds listener ports separately.
        "version" => value.as_i64() == Some(8),
        "image-mode" => value.is_bool() || matches!(value.as_str(), Some("chat" | "passthrough")),
        _ => false,
    };
    if !valid && kind == "image-mode" {
        bail!("{path} must be true, false, chat or passthrough");
    }
    if !valid {
        bail!("{path} has an invalid type");
    }
    Ok(())
}

fn walk_at(value: &Value, schema: &Schema, path: &str, pointer: &str, strict: bool) -> anyhow::Result<()> {
    if value.is_null() {
        // `routing` and `models` may be null, which leaves all their settings unset.
        if schema.get("fields").is_some() && !matches!(path, "config.routing" | "config.models") {
            bail!("{path} must be a mapping");
        }
        if schema.get("list").is_some() && path.starts_with("config.api-keys.") && !path.contains('[') {
            bail!("{path} must be a list");
        }
        return Ok(());
    }
    if let Some(kind) = scalar(schema).filter(|_| schema.is_string() || !value.is_mapping()) {
        return check_scalar(value, kind, path);
    }
    if let Some(inner) = schema.get("optional") {
        return walk(value, inner, path, pointer, strict);
    }
    if let Some(inner) = schema.get("list") {
        for (i, item) in value
            .as_sequence()
            .with_context(|| format!("{path} must be a list"))?
            .iter()
            .enumerate()
        {
            walk(item, inner, &format!("{path}[{i}]"), &format!("{pointer}/{i}"), strict)?;
        }
        return Ok(());
    }
    let map = value
        .as_mapping()
        .with_context(|| format!("{path} must be a mapping"))?;
    let group = path.starts_with("config.api-keys.")
        && path.ends_with(']')
        && schema.get("fields").and_then(|s| s.get("keys")).is_some();
    if group && map.get("keys").and_then(Value::as_sequence).is_none() {
        return Err(ValidationPath::at(
            anyhow::anyhow!("{path}.keys must be a list"),
            format!("{pointer}/keys"),
        ));
    }
    let native_group = group && !path.starts_with("config.api-keys.openai-compatibility[");
    let native_key = path.starts_with("config.api-keys.")
        && !path.starts_with("config.api-keys.openai-compatibility[")
        && path.contains("].keys[")
        && path.matches('[').count() == 2
        && path.ends_with(']');
    for (key, value) in map {
        let key = key.as_str().context("config keys must be strings")?;
        let child_pointer = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
        if native_key && key == "base-url" {
            return Err(ValidationPath::at(
                anyhow::anyhow!("{path}: base-url belongs to the group"),
                child_pointer,
            ));
        }
        if let Some(inner) = schema.get("map") {
            walk(value, inner, &format!("{path}.{key}"), &child_pointer, strict)?;
        } else if let Some(inner) = schema.get("fields").and_then(|f| f.get(key)) {
            walk(value, inner, &format!("{path}.{key}"), &child_pointer, strict)?;
        } else if strict || native_group {
            return Err(ValidationPath::at(
                anyhow::anyhow!("unknown setting {path}.{key}"),
                child_pointer,
            ));
        }
    }
    Ok(())
}

/// Go's OAuth-only scope: every `oauth.providers.*` leaf field (a Go non-struct
/// field) whose v8 path is present in `source`, a null value included.
pub(super) fn oauth_only_paths(source: &Value) -> std::collections::BTreeSet<String> {
    fn walk(node: &Value, schema: &Schema, path: &mut Vec<String>, out: &mut std::collections::BTreeSet<String>) {
        let schema = schema.get("optional").unwrap_or(schema);
        let Some(fields) = schema.get("fields").and_then(Schema::as_object) else {
            out.insert(path.join("."));
            return;
        };
        for (name, field) in fields {
            if let Some(child) = node.as_mapping().and_then(|m| m.get(name.as_str())) {
                path.push(name.clone());
                walk(child, field, path, out);
                path.pop();
            }
        }
    }
    let mut out = std::collections::BTreeSet::new();
    let providers = source.get("oauth").and_then(|o| o.get("providers"));
    let schema = SCHEMA
        .pointer("/fields/oauth/fields/providers")
        .expect("schema.json has oauth.providers");
    if let Some(node) = providers {
        walk(node, schema, &mut vec!["oauth".into(), "providers".into()], &mut out);
    }
    out
}

/// Sets the field at the dotted v8 `path` to its Go zero value: scalars by kind,
/// lists and maps removed (nil).
pub(super) fn zero_at(doc: &mut Value, path: &str) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut schema = &*SCHEMA;
    for part in &parts {
        let inner = schema.get("optional").unwrap_or(schema);
        match inner.get("fields").and_then(|f| f.get(*part)) {
            Some(next) => schema = next,
            None => return,
        }
    }
    let Some((last, parents)) = parts.split_last() else {
        return;
    };
    let Some(map) = parents
        .iter()
        .try_fold(&mut *doc, |node, part| node.as_mapping_mut()?.get_mut(*part))
        .and_then(Value::as_mapping_mut)
    else {
        return;
    };
    match schema.as_str().and_then(zero_of) {
        Some(zero) if map.contains_key(*last) => {
            map.insert(Value::from(*last), zero);
        }
        _ => {
            map.remove(*last);
        }
    }
}

fn zero_of(kind: &str) -> Option<Value> {
    match kind {
        "bool" | "image-mode" => Some(Value::Bool(false)),
        "int" | "port" => Some(Value::from(0)),
        "string" | "seconds" => Some(Value::from("")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(text: &str) -> Value {
        serde_yaml_ng::from_str(text).unwrap()
    }

    /// `oauth.providers.codex.chatgpt-keep-alive` is a cooker addition in the schema:
    /// strict management writes accept it as a bool and still reject other keys Go does not
    /// know.
    #[test]
    fn chatgpt_keep_alive_is_a_known_codex_bool() {
        let on = yaml("oauth:\n  providers:\n    codex:\n      chatgpt-keep-alive: true\n");
        validate(&on, true).unwrap();
        let wrong = yaml("oauth:\n  providers:\n    codex:\n      chatgpt-keep-alive: [1]\n");
        assert!(validate(&wrong, true).is_err());
        let other = yaml("oauth:\n  providers:\n    codex:\n      chatgpt-keep-alive-2: true\n");
        assert!(validate(&other, true).is_err());
    }

    #[test]
    fn claude_cache_telemetry_survives_strict_writes() {
        let on = yaml("observability: {usage: {claude-cache-telemetry: true}}");
        validate(&on, true).unwrap();
        assert!(validate(&yaml("observability: {usage: {claude-cache-telemetry: [true]}}"), true).is_err());
    }

    #[test]
    fn strict_validation_rejects_vertex_key_interactions() {
        let config = yaml("api-keys: {vertex: [{keys: [{api-key: fixture, interactions: true}]}]}");
        let err = validate(&config, true).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ValidationPath>().unwrap().pointer,
            "/api-keys/vertex/0/keys/0/interactions"
        );
    }
}
