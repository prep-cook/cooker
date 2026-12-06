//! cooker-next settings beyond the 546ca49d layout: the quota-limited control keys
//! (`access.control-keys`), `quota.directory` (owner decisions of 2026-11-18) and the
//! native continuation switches (design §3 "2026-11-20：xAI 加入原生续接与开关").
//!
//! The control-key and quota readers are slice 1's (`ck-config/src/lib.rs` `Access::read`,
//! `quota_directory` at cooker-next `8ecdd85`), now run over the decoded document.
//! `quota.directory` keeps the path as written: the assembly layer, which knows where the
//! config came from, resolves a relative one (design §4: this crate reads no file).

use std::path::PathBuf;

use anyhow::bail;
use serde_yaml_ng::{Mapping, Value};

use crate::gostr::GoStr;
use crate::{lookup, string_or_empty};

/// One `access.control-keys` entry: a balance is filed by `reference`, never by the key value.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ControlKey {
    /// `ref`: the stable record reference.
    pub reference: String,
    /// `key`: the value a client presents.
    pub key: String,
}

// Do not derive Debug: key values never reach diagnostic output.
impl std::fmt::Debug for ControlKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlKey")
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

/// `access.control-keys`, checked against the legacy `api_keys` (already normalized).
/// Errors name positions and references, never key values.
pub(crate) fn control_keys(root: &Mapping, api_keys: &[String]) -> anyhow::Result<Vec<ControlKey>> {
    let entries: &[Value] = match lookup(root, "access.control-keys") {
        None | Some(Value::Null) => &[],
        Some(Value::Sequence(seq)) => seq,
        Some(_) => bail!("access.control-keys must be a list"),
    };
    let mut out: Vec<ControlKey> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let name = format!("access.control-keys[{i}]");
        let Some(entry) = entry.as_mapping() else {
            bail!("{name} must be a mapping with ref and key");
        };
        let reference = string_or_empty(entry.get("ref"), &format!("{name}.ref"))?
            .trim()
            .to_owned();
        let key = string_or_empty(entry.get("key"), &format!("{name}.key"))?
            .trim()
            .to_owned();
        if reference.is_empty() {
            bail!("{name}.ref must not be empty");
        }
        if key.is_empty() {
            bail!("{name}.key must not be empty");
        }
        if let Some(j) = out.iter().position(|k| k.reference == reference) {
            bail!("{name}.ref repeats access.control-keys[{j}].ref ({reference})");
        }
        if let Some(j) = out.iter().position(|k| k.key == key) {
            bail!("{name}.key repeats the key value of access.control-keys[{j}]");
        }
        if api_keys.contains(&key) {
            bail!("{name}.key repeats a key value of access.api-keys");
        }
        out.push(ControlKey { reference, key });
    }
    Ok(out)
}

/// `quota.directory` as written, trimmed; required when control keys exist.
pub(crate) fn quota_directory(root: &Mapping, control_keys: &[ControlKey]) -> anyhow::Result<Option<PathBuf>> {
    let directory = match lookup(root, "quota.directory") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = string_or_empty(Some(value), "quota.directory")?;
            let text = text.trim();
            if text.is_empty() {
                bail!("quota.directory must not be empty; there is no default");
            }
            Some(PathBuf::from(text))
        }
    };
    if !control_keys.is_empty() && directory.is_none() {
        bail!("quota.directory is required when access.control-keys is set; there is no default");
    }
    Ok(directory)
}

/// `responses.native-continuation-exclude`, lowercased (design §3 2026-11-20; parent ruling on
/// the shape: the pi extension's `responseCheckpointExclude`). Absent, null or `[]` excludes
/// nothing; each member must be a string (`true`/`false` or a number is refused; an unquoted
/// `no` or `off` is text to yaml.v3 and to this reader, so it is a pattern).
pub(crate) fn native_continuation_exclude(document: &Value) -> anyhow::Result<Vec<String>> {
    let items = match document
        .get("responses")
        .and_then(|r| r.get("native-continuation-exclude"))
    {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Sequence(items)) => items,
        Some(_) => bail!("responses.native-continuation-exclude: must be a list"),
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| match item {
            Value::String(s) => Ok(s.trim().go_lower()),
            _ => bail!("responses.native-continuation-exclude[{i}]: must be a string"),
        })
        .collect()
}

/// An `api-keys.openai-compatibility` entry or `api-keys.xai` group allows native
/// continuation unless its `native-continuation` is false. The schema already refused a
/// non-boolean and turned YAML 1.1 spellings into booleans.
pub fn entry_native_continuation(entry: &Mapping) -> bool {
    entry.get("native-continuation").and_then(Value::as_bool) != Some(false)
}
