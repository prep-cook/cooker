//! Usage and completion status of a response.

use super::*;

/// The Interactions payload Go parses usage from, without the client-facing model (Go
/// sets the response model only from upstream usage).
pub(super) fn usage_payload(payload: &[u8], model_path: &str) -> Vec<u8> {
    let mut out = payload.to_vec();
    gj::delete(&mut out, model_path);
    out
}

pub(super) fn interaction_id() -> String {
    let id = uuid::Uuid::new_v4().to_string();
    format!("interaction_{}", &id[..12])
}

/// Merges one frame's usage and dimension-group counts into the running total.
pub(super) fn merge_usage(total: &mut Option<Usage>, frame_usage: Option<&Usage>, groups: &[Vec<u8>]) {
    if let Some(u) = frame_usage {
        match total {
            None => *total = Some(u.clone()),
            Some(t) => {
                if u.prompt_tokens > 0 {
                    t.prompt_tokens = u.prompt_tokens;
                }
                if u.completion_tokens > 0 {
                    t.completion_tokens = u.completion_tokens;
                }
                if u.cached_tokens > 0 {
                    t.cached_tokens = u.cached_tokens;
                }
                if u.cache_write_tokens > 0 {
                    t.cache_write_tokens = u.cache_write_tokens;
                }
                if !u.request_id.is_empty() {
                    t.request_id.clone_from(&u.request_id);
                }
                if !u.model_name.is_empty() {
                    t.model_name.clone_from(&u.model_name);
                }
                for (k, v) in &u.headers {
                    t.headers.insert(k.clone(), v.clone());
                }
            }
        }
    }
    let incomplete = total
        .as_ref()
        .is_none_or(|t| t.prompt_tokens == 0 || t.completion_tokens == 0 || t.cached_tokens == 0);
    if !groups.is_empty()
        && incomplete
        && let Some((input, output, cached)) = parse_dimension_groups(groups)
    {
        let t = total.get_or_insert_with(Usage::default);
        if t.prompt_tokens == 0 {
            t.prompt_tokens = input;
        }
        if t.completion_tokens == 0 {
            t.completion_tokens = output;
        }
        if t.cached_tokens == 0 {
            t.cached_tokens = cached;
        }
    }
}

/// Status and finish reason for the last stop reason (1 and 3 are length, 11 is the
/// content filter).
pub(super) fn completion_status(stop_reason: u64) -> (&'static str, &'static str) {
    match stop_reason {
        1 | 3 => ("incomplete", "length"),
        11 => ("incomplete", "content_filter"),
        _ => ("completed", ""),
    }
}

/// Writes the usage fields the completed interaction carries under `prefix`.
pub(super) fn set_usage(out: &mut Vec<u8>, prefix: &str, usage: &Usage) {
    // Devin's prompt, cache write and cache read counts are disjoint; all three are input.
    let input = usage
        .prompt_tokens
        .wrapping_add(usage.cache_write_tokens)
        .wrapping_add(usage.cached_tokens);
    gj::set_int(out, &format!("{prefix}.total_input_tokens"), input);
    gj::set_int(out, &format!("{prefix}.total_output_tokens"), usage.completion_tokens);
    gj::set_int(out, &format!("{prefix}.total_cached_tokens"), usage.cached_tokens);
    if usage.cache_write_tokens > 0 {
        gj::set_int(out, &format!("{prefix}.cache_write_tokens"), usage.cache_write_tokens);
    }
    gj::set_int(
        out,
        &format!("{prefix}.total_tokens"),
        input.wrapping_add(usage.completion_tokens),
    );
}
