//! The credential document as Go values, whose numbers keep their text.
use ck_provider::json::GoValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Writes into `doc` what an edit changed from the metadata `before` to `after`. The rest
/// keeps the text that `doc` has: serde's copy of a number may be rounded.
pub(super) fn apply_changes(
    doc: &mut BTreeMap<String, GoValue>,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) {
    doc.retain(|key, _| after.contains_key(key) || !before.contains_key(key));
    for (key, value) in after {
        let old = before.get(key);
        if old == Some(value) {
            continue;
        }
        if let (Some(Value::Object(old)), Value::Object(new), Some(GoValue::Object(stored))) =
            (old, value, doc.get_mut(key))
        {
            apply_changes(stored, old, new);
        } else {
            doc.insert(key.clone(), GoValue::from_json(value));
        }
    }
}

/// [`set_path`] on Go's decoded model.
pub(super) fn go_set_path(doc: &mut BTreeMap<String, GoValue>, parts: &[String], value: GoValue) {
    let (last, parents) = parts.split_last().expect("non-empty path");
    let mut current = doc;
    for part in parents {
        let slot = current
            .entry(part.clone())
            .or_insert_with(|| GoValue::Object(BTreeMap::new()));
        if !matches!(slot, GoValue::Object(_)) {
            *slot = GoValue::Object(BTreeMap::new());
        }
        let GoValue::Object(next) = slot else {
            unreachable!("made an object above")
        };
        current = next;
    }
    current.insert(last.clone(), value);
}

/// Go `codex.MergeCodexCredentialsFromDisk` (internal/auth/codex/token.go): a disk
/// file with an OAuth login keeps its credential fields; otherwise they only fill
/// blanks. The disk's `siwc` always wins, its `use_siwc` when the save has none.
pub(super) fn merge_codex_from_disk(disk: &BTreeMap<String, GoValue>, doc: &mut BTreeMap<String, GoValue>) {
    const OUTER: [&str; 8] = [
        "id_token",
        "access_token",
        "refresh_token",
        "account_id",
        "last_refresh",
        "email",
        "expired",
        "plan_type",
    ];
    let text = |m: &BTreeMap<String, GoValue>, k: &str| match m.get(k) {
        Some(GoValue::String(s)) => Some(s.trim().is_empty()),
        _ => None,
    };
    let login = ["refresh_token", "last_refresh"]
        .iter()
        .any(|k| text(disk, k) == Some(false));
    let had_use_siwc = doc.contains_key("use_siwc");
    for key in OUTER {
        match disk.get(key) {
            Some(v) if login || matches!(doc.get(key), None | Some(GoValue::Null)) || text(doc, key) == Some(true) => {
                doc.insert(key.to_owned(), v.clone());
            }
            None if login => {
                doc.remove(key);
            }
            _ => {}
        }
    }
    if let Some(v) = disk.get("siwc") {
        doc.insert("siwc".into(), v.clone());
    }
    if let Some(v) = disk.get("use_siwc").filter(|_| !had_use_siwc) {
        doc.insert("use_siwc".into(), v.clone());
    }
}
