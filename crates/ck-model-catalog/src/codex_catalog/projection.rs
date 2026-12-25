//! Metadata additions over the baseline Codex client templates.

use super::{Map, apply_thinking, filter_modalities, set_modalities, string};
use ck_provider::json::GoValue;
use ck_provider::registry::ThinkingSupport;

/// Apply the shared listing metadata to the finished client template, without changing
/// membership, capabilities used for inference, or existing fields on the default chain.
pub fn project_metadata(
    body: &mut GoValue,
    cfg: &ck_config::Config,
    models: &[&ck_provider::registry::dynamic::Spec],
    version: &str,
) {
    let GoValue::Object(body) = body else { return };
    let Some(GoValue::Array(entries)) = body.get_mut("models") else {
        return;
    };
    let edits = crate::listing::metadata_edits(cfg, models);
    let by_slug: std::collections::HashMap<_, _> = models.iter().map(|m| m.id.as_str()).zip(edits).collect();
    for entry in entries {
        let GoValue::Object(entry) = entry else { continue };
        if let Some(edits) = by_slug.get(string(entry, "slug").as_str()) {
            for edit in edits {
                project_field(entry, edit, version);
            }
        }
    }
}

fn project_field(entry: &mut Map, edit: &crate::metadata::ListingEdit, version: &str) {
    let keys: &[&str] = match edit.key {
        "context_length" | "inputTokenLimit" => &["context_window", "max_context_window"],
        "max_completion_tokens" | "outputTokenLimit" => &["max_tokens"],
        "supportedInputModalities" => &["input_modalities"],
        "supportedOutputModalities" => &["output_modalities"],
        "thinking" => &["supported_reasoning_levels", "default_reasoning_level"],
        _ => return,
    };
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
