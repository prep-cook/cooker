//! Config document shape checks and mapping edits, separate from the runtime snapshot.
use anyhow::{Context, bail};
use serde_yaml_ng::{Mapping, Value};

use super::{lookup, validate_shape};

const SHARED: &[&str] = &[
    "priority",
    "prefix",
    "proxy-url",
    "models",
    "headers",
    "excluded-models",
    "disable-cooling",
    "request-retry",
    "request-scoped-errors",
];

#[derive(Clone)]
pub struct ConfigDocument(Value);

impl ConfigDocument {
    #[cfg(test)]
    pub(super) fn parse(text: &str) -> anyhow::Result<Self> {
        let root = match super::read_yaml(text)? {
            Value::Mapping(root) => root,
            Value::Null if text.trim().is_empty() => Mapping::new(),
            _ => bail!("config must be a mapping"),
        };
        Self::from_mapping(root)
    }

    pub(super) fn from_mapping(mut root: Mapping) -> anyhow::Result<Self> {
        validate_shape(&root)?;
        root.insert(Value::from("config-version"), Value::from(8));
        Ok(Self(Value::Mapping(root)))
    }

    /// A stored document, taken as it is for resource edits.
    pub fn from_value(value: Value) -> Self {
        Self(value)
    }

    pub fn value(&self) -> &Value {
        &self.0
    }
    pub fn into_value(self) -> Value {
        self.0
    }
    pub fn get(&self, parts: &[&str]) -> Option<&Value> {
        let mut node = &self.0;
        for part in parts {
            node = node.as_mapping()?.get(*part)?;
        }
        Some(node)
    }

    /// Replaces the value at `parts`: mapping keys, never sequence indexes.
    pub fn update(&mut self, parts: &[&str], value: Value) -> anyhow::Result<()> {
        let mut dst = &mut self.0;
        for part in parts {
            if part.is_empty() {
                bail!("invalid_path");
            }
            let map = dst.as_mapping_mut().context("invalid_path")?;
            dst = map
                .entry(Value::from(*part))
                .or_insert_with(|| Value::Mapping(Mapping::new()));
        }
        *dst = value;
        Ok(())
    }
}

/// Go `flattenV8`'s shape check: every struct section of the schema that is present
/// must be a mapping. `routing` and `models` may also be null, which decodes into their
/// zero settings. `root` is the merge-expanded document.
pub(super) fn shape_error(root: &Mapping) -> Option<String> {
    const NULLABLE: [&str; 2] = ["routing", "models"];
    super::schema::struct_paths()
        .iter()
        .find_map(|path| match lookup(root, path) {
            None | Some(Value::Mapping(_)) => None,
            Some(Value::Null) if NULLABLE.contains(&path.as_str()) => None,
            Some(_) => Some(format!("{path} must be a mapping")),
        })
}

/// Go `flattenV8`'s key group expansion (`expandV8Groups`), in schema family order, the
/// group keys' weights included. `root` is the merge-expanded document.
pub(super) fn group_error(root: &Mapping) -> Option<String> {
    let groups = root.get("api-keys").and_then(Value::as_mapping)?;
    for family in super::schema::api_key_families() {
        let Some(groups) = groups.get(family) else {
            continue;
        };
        let Some(groups) = groups.as_sequence() else {
            return Some(format!("api-keys.{family} must be a list"));
        };
        for (index, group) in groups.iter().enumerate() {
            let Some(group) = group.as_mapping() else {
                return Some(format!("api-keys.{family}[{index}] must be a mapping"));
            };
            let Some(keys) = group.get("keys").and_then(Value::as_sequence) else {
                return Some(format!("api-keys.{family}[{index}].keys must be a list"));
            };
            if let Some(e) = weight_error(keys, &format!("api-keys.{family}.keys")) {
                return Some(e);
            }
            if family == "openai-compatibility" {
                continue;
            }
            let unsupported = group.keys().map(|k| k.as_str().unwrap_or_default()).find(|field| {
                !["name", "base-url", "keys", "disabled", "prices"].contains(field)
                        && !SHARED.contains(field)
                        // An xAI group may turn native continuation off.
                        && !(family == "xai" && *field == "native-continuation")
            });
            if let Some(field) = unsupported {
                return Some(format!("api-keys.{family}: unsupported group field {field}"));
            }
            for key in keys {
                let Some(key) = key.as_mapping() else {
                    return Some(format!("api-keys.{family} key must be a mapping"));
                };
                if key.contains_key("base-url") {
                    return Some(format!("api-keys.{family}: base-url belongs to the group"));
                }
            }
        }
    }
    None
}

/// Go `validateWeightSequenceNode`: the first weight that is not an integer node or is
/// above the limit, as `<path>[<i>].weight: <reason>`.
fn weight_error(items: &[Value], path: &str) -> Option<String> {
    items.iter().enumerate().find_map(|(i, item)| {
        let weight = item.as_mapping()?.get("weight")?;
        let reason = match weight.as_i64() {
            None => "weight must be an integer",
            Some(w) if w > 1_000_000 => "weight must not exceed 1000000",
            Some(_) => return None,
        };
        Some(format!("{path}[{i}].weight: {reason}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_replaces_the_value_at_a_path_of_mapping_keys() {
        let mut d = ConfigDocument::parse("access: {api-keys: [old], other: 1}\n").unwrap();
        assert!(d.update(&["access", "api-keys", "0"], Value::from("x")).is_err());
        d.update(&["access"], serde_yaml_ng::from_str("{api-keys: null}").unwrap())
            .unwrap();
        assert!(d.get(&["access", "api-keys"]).unwrap().is_null());
        assert!(d.get(&["access", "other"]).is_none());
    }
}
