//! The credential document as Go values.
use ck_provider::json::GoValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub(super) const ALIASES: &[(&str, &str)] = &[
    ("api-key", "api_key"),
    ("base-url", "base_url"),
    ("disable-cooling", "disable_cooling"),
    ("excluded-models", "excluded_models"),
    ("fingerprint-profile", "fingerprint_profile"),
    ("model-aliases", "model_aliases"),
    ("openapi-location", "openapi_location"),
    ("openapi-models", "openapi_models"),
    ("proxy-url", "proxy_url"),
    ("request-retry", "request_retry"),
    ("request-scoped-errors", "request_scoped_errors"),
    ("tool-prefix-disabled", "tool_prefix_disabled"),
];

pub(super) fn canonical(key: &str) -> &str {
    ALIASES.iter().find(|(a, _)| *a == key).map_or(key, |(_, c)| *c)
}

/// Go's in-memory metadata for `meta`, the record the auth loader read with serde. A
/// number keeps its form in `prior` (the document the record's revision was saved as)
/// or becomes Go's float64 reading of its text in `loaded` (the bytes it was loaded
/// from; `strconv.ParseFloat`, correctly rounded where serde's default parse is not).
/// Without either, an integer is exact and becomes its float64; any other number's
/// path goes to `unproven`.
pub(super) fn go_map(
    meta: &Map<String, Value>,
    prior: Option<&GoValue>,
    loaded: Option<&GoValue>,
    at: &mut Vec<String>,
    unproven: &mut Vec<Vec<String>>,
) -> BTreeMap<String, GoValue> {
    fn get<'a>(v: Option<&'a GoValue>, key: &str) -> Option<&'a GoValue> {
        match v {
            Some(GoValue::Object(m)) => m.get(key),
            _ => None,
        }
    }
    meta.iter()
        .map(|(k, v)| {
            at.push(k.clone());
            let v = go_value(v, get(prior, k), get(loaded, k), at, unproven);
            at.pop();
            (k.clone(), v)
        })
        .collect()
}

fn go_value(
    v: &Value,
    prior: Option<&GoValue>,
    loaded: Option<&GoValue>,
    at: &mut Vec<String>,
    unproven: &mut Vec<Vec<String>>,
) -> GoValue {
    let float = |text: &str| {
        ck_provider::json::json_float(ck_provider::json::parse_float(text.as_bytes()))
            .unwrap_or_else(|| text.to_owned())
    };
    match v {
        Value::Null => GoValue::Null,
        Value::Bool(b) => GoValue::Bool(*b),
        Value::String(s) => GoValue::String(s.clone()),
        Value::Number(n) => {
            // The loader read the same text with the same parser, so a source number at
            // this path agrees with `n` unless the patch changed it.
            let same = |text: &str| serde_json::from_str::<Value>(text).ok().and_then(|t| t.as_f64()) == n.as_f64();
            GoValue::Number(match (prior, loaded) {
                (Some(GoValue::Number(form)), _) if same(form) => form.clone(),
                (_, Some(GoValue::Number(text))) if same(text) => float(text),
                _ => {
                    if !(n.is_i64() || n.is_u64()) {
                        unproven.push(at.clone());
                    }
                    float(&n.to_string())
                }
            })
        }
        Value::Array(items) => {
            fn get(v: Option<&GoValue>, i: usize) -> Option<&GoValue> {
                match v {
                    Some(GoValue::Array(items)) => items.get(i),
                    _ => None,
                }
            }
            GoValue::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        at.push(i.to_string());
                        let v = go_value(v, get(prior, i), get(loaded, i), at, unproven);
                        at.pop();
                        v
                    })
                    .collect(),
            )
        }
        Value::Object(map) => GoValue::Object(go_map(map, prior, loaded, at, unproven)),
    }
}

/// Go `jsonEqual` (sdk/auth/filestore.go): documents compared as `json.Unmarshal`
/// decodes them, numbers as float64, so `0` equals `-0`.
pub(super) fn go_json_equal(a: &GoValue, b: &GoValue) -> bool {
    let num = |n: &str| ck_provider::json::parse_float(n.as_bytes());
    match (a, b) {
        (GoValue::Number(x), GoValue::Number(y)) => num(x) == num(y),
        (GoValue::Object(x), GoValue::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| go_json_equal(v, w)))
        }
        (GoValue::Array(x), GoValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| go_json_equal(v, w))
        }
        _ => a == b,
    }
}

/// Go `NormalizeCredentialMetadata`: aliases move to their canonical key unless it is
/// already set.
pub(super) fn normalize_go(doc: &mut BTreeMap<String, GoValue>) {
    for (alias, canon) in ALIASES {
        if let Some(v) = doc.remove(*alias) {
            doc.entry((*canon).to_owned()).or_insert(v);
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
