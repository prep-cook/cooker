//! Grouping model variants into one listed model.

use super::{store::go_quote, *};

const COMPOUND_SUFFIXES: [(&str, &str, &str); 16] = [
    ("-low-fast", "low", ""),
    ("-medium-fast", "medium", ""),
    ("-high-fast", "high", ""),
    ("-xhigh-fast", "xhigh", ""),
    ("-max-fast", "max", ""),
    ("-none-fast", "none", ""),
    ("-low-priority", "low", ""),
    ("-medium-priority", "medium", ""),
    ("-high-priority", "high", ""),
    ("-xhigh-priority", "xhigh", ""),
    ("-max-priority", "max", ""),
    ("-none-priority", "none", ""),
    ("-thinking-1m", "", "-1m"),
    ("-thinking", "", ""),
    ("-max-1m", "max", "-1m"),
    ("-none-1m", "none", "-1m"),
];

const SIMPLE_SUFFIXES: [(&str, &str); 7] = [
    ("-none", "none"),
    ("-minimal", "minimal"),
    ("-low", "low"),
    ("-medium", "medium"),
    ("-high", "high"),
    ("-xhigh", "xhigh"),
    ("-max", "max"),
];

const UPPER_SUFFIXES: [(&str, &str); 8] = [
    ("_NONE", "none"),
    ("_MINIMAL", "minimal"),
    ("_LOW", "low"),
    ("_MEDIUM", "medium"),
    ("_HIGH", "high"),
    ("_XHIGH", "xhigh"),
    ("_MAX", "max"),
    ("_THINKING", "high"),
];

const DISPLAY_SUFFIXES: [&str; 26] = [
    " Low Fast",
    " Medium Fast",
    " High Fast",
    " XHigh Fast",
    " Max Fast",
    " Low Thinking Fast",
    " Medium Thinking Fast",
    " High Thinking Fast",
    " XHigh Thinking Fast",
    " Max Thinking Fast",
    " No Thinking Fast",
    " Low Thinking",
    " Medium Thinking",
    " High Thinking",
    " XHigh Thinking",
    " Max Thinking",
    " No Thinking",
    " Low",
    " Medium",
    " High",
    " XHigh",
    " Max",
    " None",
    " Minimal",
    " Thinking",
    " Fast",
];

/// `splitDevinModelID`: the base model of an effort variant and that effort.
// ponytail: ASCII case mapping; Go's ToUpper/ToLower differ only for non-ASCII IDs.
pub fn split_model_id(clean: &str) -> (String, String) {
    if clean == "swe-1-6-slow" {
        return (clean.to_owned(), String::new());
    }
    if clean == "swe-1-6-fast" {
        return ("swe-1-6".into(), String::new());
    }
    let upper = clean.to_ascii_uppercase();
    for (suffix, effort) in UPPER_SUFFIXES {
        if upper.ends_with(suffix) {
            return (clean[..clean.len() - suffix.len()].to_owned(), effort.into());
        }
    }
    for (suffix, effort, readd) in COMPOUND_SUFFIXES {
        if let Some(base) = clean.strip_suffix(suffix) {
            return (format!("{base}{readd}"), effort.into());
        }
    }
    for (suffix, effort) in SIMPLE_SUFFIXES {
        if let Some(base) = clean.strip_suffix(suffix) {
            return (base.to_owned(), effort.into());
        }
    }
    (clean.to_owned(), String::new())
}

/// `cleanDevinDisplayName`: strips effort words from the end, repeatedly.
/// ponytail: matches suffixes with ASCII lowercasing, a parity limit for non-ASCII
/// names. Go compares `strings.ToLower` forms, then cuts the original by the suffix's
/// byte length: it turns "X MİNİMAL" into "X M", and for "X ThİnKİng" it cuts inside
/// U+0130 and yields invalid UTF-8, which a Rust `String` cannot hold. Upgrade path:
/// compare `go_lower` forms and reproduce Go's byte cut where it lands on a char boundary.
pub(super) fn clean_display_name(name: &str) -> String {
    let mut trimmed = name.trim().to_owned();
    loop {
        let lower = trimmed.to_ascii_lowercase();
        let Some(suffix) = DISPLAY_SUFFIXES
            .iter()
            .find(|s| lower.ends_with(&s.to_ascii_lowercase()))
        else {
            return trimmed;
        };
        trimmed = trimmed[..trimmed.len() - suffix.len()].trim().to_owned();
    }
}

fn level_rank(level: &str) -> u8 {
    match level {
        "none" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        "fast" => 7,
        "priority" => 8,
        _ => 99,
    }
}

fn push_unique(target: &mut Vec<String>, items: &[String]) {
    for item in items {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

/// `aggregateDevinModels`.
pub(super) fn aggregate(models: Vec<Model>) -> Vec<Model> {
    let mut order: Vec<(Model, Vec<String>)> = Vec::new();
    for m in models {
        let clean = m.id.trim();
        let clean = clean.strip_prefix("devin/").unwrap_or(clean).go_lower();
        let (mut base, effort) = split_model_id(&clean);
        if base.is_empty() {
            base.clone_from(&clean);
        }
        let namespaced = format!("devin/{base}");
        let is_base = base == clean;
        let index = match order.iter().position(|(e, _)| e.id == namespaced) {
            Some(i) => i,
            None => {
                let mut entry = m.clone();
                entry.id.clone_from(&namespaced);
                entry.display_name = clean_display_name(&m.display_name);
                if entry.display_name.is_empty() {
                    entry.display_name.clone_from(&m.display_name);
                }
                order.push((entry, Vec::new()));
                order.len() - 1
            }
        };
        let (entry, levels) = &mut order[index];
        if is_base {
            if !m.display_name.is_empty() {
                entry.display_name = clean_display_name(&m.display_name);
            }
            if !m.owned_by.is_empty() {
                entry.owned_by.clone_from(&m.owned_by);
            }
        }
        entry.context_length = entry.context_length.max(m.context_length);
        entry.max_completion_tokens = entry.max_completion_tokens.max(m.max_completion_tokens);
        entry.input_token_limit = entry.input_token_limit.max(m.input_token_limit);
        entry.output_token_limit = entry.output_token_limit.max(m.output_token_limit);
        push_unique(&mut entry.supported_input_modalities, &m.supported_input_modalities);
        push_unique(&mut entry.supported_output_modalities, &m.supported_output_modalities);
        push_unique(&mut entry.supported_generation_methods, &m.supported_generation_methods);
        if let Some(thinking) = &m.thinking {
            if is_base || entry.thinking.is_none() {
                entry.thinking = Some(thinking.clone());
            }
            for l in &thinking.levels {
                if !l.is_empty() && l != "priority" && !levels.contains(l) {
                    levels.push(l.clone());
                }
            }
        }
        if !effort.is_empty() && effort != "priority" && !levels.contains(&effort) {
            levels.push(effort);
        }
    }
    order
        .into_iter()
        .map(|(mut m, mut levels)| {
            if !levels.is_empty() {
                levels.sort_by(|a, b| level_rank(a).cmp(&level_rank(b)).then_with(|| a.cmp(b)));
                m.thinking.get_or_insert_with(ThinkingSupport::default).levels = levels;
            }
            if m.kind.is_empty() {
                m.kind = "devin".into();
            }
            if m.object.is_empty() {
                m.object = "model".into();
            }
            if m.supported_input_modalities.is_empty() {
                m.supported_input_modalities = vec!["text".into()];
            }
            if m.supported_output_modalities.is_empty() {
                m.supported_output_modalities = vec!["text".into()];
            }
            if m.input_token_limit == 0 && m.context_length > 0 {
                m.input_token_limit = m.context_length;
            }
            if m.output_token_limit == 0 && m.max_completion_tokens > 0 {
                m.output_token_limit = m.max_completion_tokens;
            }
            if m.supported_generation_methods.is_empty() {
                m.supported_generation_methods = vec!["generateContent".into(), "countTokens".into()];
            }
            m
        })
        .collect()
}

/// `sanitizeAndValidateDevinModels`.
pub(super) fn sanitize(models: Vec<Option<Model>>) -> Result<Vec<Model>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(models.len());
    for (i, m) in models.into_iter().enumerate() {
        let Some(mut m) = m else {
            return Err(format!("model at index {i} is null"));
        };
        let mut id = m.id.trim().to_owned();
        if id.is_empty() {
            return Err(format!("model at index {i} has empty id"));
        }
        if !id.go_lower().starts_with("devin/") {
            id = format!("devin/{id}");
        }
        let id = id.go_lower();
        if !seen.insert(id.clone()) {
            return Err(format!("duplicate model id: {}", go_quote(&id)));
        }
        m.id = id;
        out.push(m);
    }
    Ok(aggregate(out))
}
