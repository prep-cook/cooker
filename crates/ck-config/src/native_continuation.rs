//! The native continuation switches cooker adds (2026-11-20).

use serde_yaml_ng::{Mapping, Value};

use crate::{ValidationPath, gostr::GoStr};

/// `responses.native-continuation-exclude`, lowercased (2026-11-20; the shape is
/// the pi extension's `responseCheckpointExclude`). Absent, null or `[]` excludes
/// nothing; each member must be a string (`true`/`false` or a number is refused; an unquoted
/// `no` or `off` is text, so it is a pattern).
pub(crate) fn native_continuation_exclude(document: &Value) -> anyhow::Result<Vec<String>> {
    let items = match document
        .get("responses")
        .and_then(|r| r.get("native-continuation-exclude"))
    {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Sequence(items)) => items,
        Some(_) => {
            return Err(ValidationPath::message(
                "/responses/native-continuation-exclude",
                "responses.native-continuation-exclude: must be a list",
            ));
        }
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| match item {
            Value::String(s) => Ok(s.trim().go_lower()),
            _ => Err(ValidationPath::message(
                format!("/responses/native-continuation-exclude/{i}"),
                format!("responses.native-continuation-exclude[{i}]: must be a string"),
            )),
        })
        .collect()
}

/// An `api-keys.openai-compatibility` entry or `api-keys.xai` group allows native
/// continuation unless its `native-continuation` is false. The schema already refused a
/// non-boolean.
pub fn entry_native_continuation(entry: &Mapping) -> bool {
    entry.get("native-continuation").and_then(Value::as_bool) != Some(false)
}
