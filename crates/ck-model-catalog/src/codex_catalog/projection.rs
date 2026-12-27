//! Metadata additions over the baseline Codex client templates.

use std::collections::HashMap;

use super::{Map, apply_thinking, filter_modalities, set_modalities};
use crate::metadata::ListingEdit;
use ck_provider::json::GoValue;
use ck_provider::registry::ThinkingSupport;

/// The shared listing metadata of each served model, by slug.
pub type Metadata = HashMap<String, Vec<ListingEdit>>;

/// The configured metadata chain's edits for `models`.
pub fn metadata(cfg: &ck_config::Config, models: &[&ck_provider::registry::dynamic::Spec]) -> Metadata {
    let fallback = crate::metadata::fallback(cfg);
    if fallback.disabled() {
        return Metadata::new();
    }
    let info: Vec<_> = models.iter().map(|model| model.listing_info()).collect();
    let edits = crate::listing::metadata_edits(&fallback, info.iter());
    info.into_iter().map(|row| row.id).zip(edits).collect()
}

/// The entry fields a listing edit speaks about.
fn entry_keys(edit: &ListingEdit) -> &'static [&'static str] {
    match edit.key {
        "context_length" | "inputTokenLimit" => &["context_window", "max_context_window"],
        "max_completion_tokens" | "outputTokenLimit" => &["max_tokens"],
        "supportedInputModalities" => &["input_modalities"],
        "supportedOutputModalities" => &["output_modalities"],
        "thinking" => &["supported_reasoning_levels", "default_reasoning_level"],
        _ => &[],
    }
}

/// Removes from a copy of the generic template the fields the metadata has a value for:
/// they describe the template's own model. Applied before the listed model's facts are
/// written, so those still rank above the metadata.
pub(super) fn drop_template_fields(entry: &mut Map, edits: &[ListingEdit]) {
    for edit in edits.iter().filter(|edit| edit.value.is_some()) {
        for key in entry_keys(edit) {
            entry.remove(*key);
        }
    }
}

/// Applies the metadata to a finished entry, without changing membership, capabilities
/// used for inference, or existing fields on the default chain.
pub(super) fn project_metadata(entry: &mut Map, edits: &[ListingEdit], version: &str) {
    for edit in edits {
        project_field(entry, edit, version);
    }
}

fn project_field(entry: &mut Map, edit: &ListingEdit, version: &str) {
    let keys = entry_keys(edit);
    if !edit.replace && keys.iter().any(|key| entry.contains_key(*key)) {
        return;
    }
    let Some(value) = &edit.value else {
        for key in keys {
            entry.remove(*key);
        }
        if edit.key == "supportedInputModalities" {
            entry.remove("supports_image_detail_original");
        }
        return;
    };
    let strings = || {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    match edit.key {
        "thinking" => apply_thinking(
            entry,
            &ThinkingSupport {
                levels: strings(),
                ..Default::default()
            },
            version,
        ),
        "supportedInputModalities" => set_modalities(entry, filter_modalities(&strings())),
        _ => {
            for key in keys {
                entry.insert((*key).to_owned(), GoValue::from_json(value));
            }
        }
    }
}
