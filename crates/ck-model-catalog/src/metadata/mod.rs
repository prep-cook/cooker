// Source: xz-dev/openai-api-pi-extension efd65ed src/model-metadata.ts (the metadata-core
// compile engine AI-gateway services/routing/model-catalog vendors), ported to Rust.
//! The catalog fallback layer: model metadata (context window, output limit, modalities,
//! reasoning levels) for models that are already registered, resolved through an ordered
//! source chain over bundled models.dev and modelparams.dev snapshots (design §4
//! `ck-model-catalog`, parent ruling P2).
//!
//! - **Membership** comes only from ck-provider's registry. The compiler resolves fields for
//!   public ids it is given and never creates a model or a target.
//! - **Chain entries** are `models.dev/<provider>/<access>[/<model>]`,
//!   `modelparams.dev/<provider>/<access>[/<model>]`, `@creator` in the provider segment
//!   (the model maker, located through models.dev canonical identity), `@default` (the root
//!   chain) and the record source `@self` (the model's registered row).
//! - **Rules** are ordered. The host matches each rule's glob against a public id. A later
//!   matching rule's `chain` replaces the chain, and every matching rule's `overrides` is
//!   kept in order as an RFC 7396 patch.
//!
//! Not ported: the per-hit candidate and mark bookkeeping that only feeds the extension's
//! inspection views (`buildCandidates`, `HitMarks`). It never changes a resolved field.

mod bundled;
mod compile;
mod fallback;
mod index;
#[cfg(test)]
mod index_build;
#[cfg(test)]
mod tables;

#[cfg(test)]
mod tests;

use serde_json::{Map, Value};

pub use ck_config::metadata::{
    Access, ChainEntry, ChainError, DEFAULT_CHAIN, RECORD_SOURCES, Site, chain_error, expand_chain, js_quote,
    parse_chain_entry,
};
pub(crate) use compile::{CompiledModel, PlanNode, Rule, compile};
pub use fallback::{Fallback, ListingEdit, fallback};

/// Normalized metadata fields of one source, keyed by canonical field name.
pub type Fields = Map<String, Value>;

/// The bundled data versions: `@opencode-ai/models` (models.dev), its snapshot time, and
/// `modelparams`.
pub const DATA_VERSIONS: (&str, &str, &str) = (
    bundled::MODELS_DEV_VERSION,
    bundled::MODELS_DEV_GENERATED_AT,
    bundled::MODELPARAMS_VERSION,
);

// ---------------------------------------------------------------------------
// Query expansion (last `/` segment only).
// ---------------------------------------------------------------------------

/// `querySegment`: the text after the last `/` of the public id.
pub fn query_segment(public_id: &str) -> &str {
    public_id.rsplit('/').next().unwrap_or(public_id)
}

/// `QUERY_SEPARATOR_CHAR`: `[\s._-]`, with JavaScript's `\s` (Unicode White_Space plus
/// U+FEFF, without U+0085).
pub(crate) fn is_separator(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || matches!(c, '\u{feff}' | '.' | '_' | '-')
}

/// The case canonicalization of a non-unicode JavaScript regex with the `i` flag.
pub(crate) fn canon_char(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) if !(c as u32 >= 128 && (u as u32) < 128) => u,
        _ => c,
    }
}

/// `DATE_SUFFIX` (`-(?:\d{8}|\d{4}-\d{2}-\d{2})$`): the text without a trailing date.
fn strip_date(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let n = b.len();
    if n >= 9 && b[n - 9] == b'-' && digits(n - 8..n) {
        return Some(&s[..n - 9]);
    }
    if n >= 11
        && b[n - 11] == b'-'
        && digits(n - 10..n - 6)
        && b[n - 6] == b'-'
        && digits(n - 5..n - 3)
        && b[n - 3] == b'-'
        && digits(n - 2..n)
    {
        return Some(&s[..n - 11]);
    }
    None
}

/// `buildQueryRegex`: an anchored, case-insensitive pattern where every separator
/// character becomes one optional separator; `None` when nothing matchable remains.
pub(crate) struct QueryPattern(Vec<Option<char>>);

impl QueryPattern {
    pub(crate) fn new(segment: &str) -> Option<Self> {
        if !segment.chars().any(|c| !is_separator(c)) {
            return None;
        }
        Some(Self(segment.chars().map(|c| (!is_separator(c)).then_some(c)).collect()))
    }

    pub(crate) fn matches(&self, key: &str) -> bool {
        let key: Vec<char> = key.chars().collect();
        // reach[j]: the pattern prefix processed so far can end at key position j.
        let mut reach = vec![false; key.len() + 1];
        reach[0] = true;
        for token in &self.0 {
            let mut next = vec![false; key.len() + 1];
            for (j, ok) in reach.iter().enumerate() {
                if !ok {
                    continue;
                }
                match token {
                    None => {
                        next[j] = true;
                        if j < key.len() && is_separator(key[j]) {
                            next[j + 1] = true;
                        }
                    }
                    Some(c) => {
                        if j < key.len() && canon_char(*c) == canon_char(key[j]) {
                            next[j + 1] = true;
                        }
                    }
                }
            }
            reach = next;
        }
        reach[key.len()]
    }
}

// ---------------------------------------------------------------------------
// The metadata-field layer.
// ---------------------------------------------------------------------------

/// `FIELD_ALIASES`, in canonical order.
const FIELD_ALIASES: [(&str, &[&str]); 8] = [
    ("context_window", &["context_window", "context_length"]),
    (
        "max_output_tokens",
        &["max_output_tokens", "max_completion_tokens", "max_tokens"],
    ),
    ("max_input_tokens", &["max_input_tokens"]),
    ("supported_reasoning_levels", &["supported_reasoning_levels"]),
    ("default_reasoning_level", &["default_reasoning_level"]),
    ("input_modalities", &["input_modalities"]),
    ("output_modalities", &["output_modalities"]),
    ("name", &["name", "display_name"]),
];

/// `fieldIsValid`.
pub fn field_is_valid(canonical: &str, value: Option<&Value>) -> bool {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return false;
    };
    match canonical {
        "context_window" | "max_output_tokens" | "max_input_tokens" => {
            value.as_f64().is_some_and(|n| n.is_finite() && n > 0.0)
        }
        "input_modalities" | "output_modalities" | "supported_reasoning_levels" => value.is_array(),
        "default_reasoning_level" | "name" => value.as_str().is_some_and(|s| !s.trim().is_empty()),
        _ => true,
    }
}

/// `fieldIsMissing`.
pub fn field_is_missing(canonical: &str, value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Array(_)) if canonical == "supported_reasoning_levels" => false,
        Some(_) => !field_is_valid(canonical, value),
    }
}

/// `normalizeFields`: the first valid alias of every canonical field; reasoning levels
/// fall back to `capabilities.effort_tiers`.
pub fn normalize_fields(input: &Map<String, Value>) -> Fields {
    let mut out = Fields::new();
    let effort_tiers = input
        .get("capabilities")
        .and_then(Value::as_object)
        .and_then(|c| c.get("effort_tiers"))
        .filter(|v| v.is_array());
    for (canonical, aliases) in FIELD_ALIASES {
        for alias in aliases {
            if let Some(value) = input.get(*alias).filter(|v| field_is_valid(canonical, Some(v))) {
                out.insert(canonical.to_owned(), value.clone());
                break;
            }
        }
        if !out.contains_key(canonical)
            && canonical == "supported_reasoning_levels"
            && let Some(tiers) = effort_tiers
        {
            out.insert(canonical.to_owned(), tiers.clone());
        }
    }
    out
}

/// `mergePatch`: RFC 7396 JSON Merge Patch; prototype keys are skipped as in the source.
pub fn merge_patch(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        if matches!(key.as_str(), "__proto__" | "constructor" | "prototype") {
            continue;
        }
        match value {
            Value::Null => {
                target.shift_remove(key);
            }
            Value::Object(inner) => {
                let mut current = match target.get(key) {
                    Some(Value::Object(m)) => m.clone(),
                    _ => Map::new(),
                };
                merge_patch(&mut current, inner);
                target.insert(key.clone(), Value::Object(current));
            }
            other => {
                target.insert(key.clone(), other.clone());
            }
        }
    }
}

/// `resolveChainFields`: each field takes the first plan node that provides a non-null
/// value. `record` reads a record source's raw row for this model, at most once per keyword.
pub fn resolve_chain_fields(
    model: &CompiledModel,
    mut record: impl FnMut(&str, &str) -> Option<Map<String, Value>>,
) -> Fields {
    let mut fields = Fields::new();
    let mut cache: Vec<(String, Fields)> = Vec::new();
    for node in &model.plan {
        let source: &Fields = match node {
            PlanNode::Record { keyword } => {
                if !cache.iter().any(|(k, _)| k == keyword) {
                    let row = record(keyword, &model.public_id)
                        .map(|row| normalize_fields(&row))
                        .unwrap_or_default();
                    cache.push((keyword.clone(), row));
                }
                &cache.iter().find(|(k, _)| k == keyword).expect("cached above").1
            }
            PlanNode::External(entry) => &entry.fields,
        };
        for (key, value) in source {
            if value.is_null() || fields.contains_key(key) {
                continue;
            }
            fields.insert(key.clone(), value.clone());
        }
    }
    fields
}
