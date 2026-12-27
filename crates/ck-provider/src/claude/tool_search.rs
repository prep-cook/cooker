//! Which Claude models take `tool_search` (`upstream.claude.tool-search`): Go
//! helps/claude_tool_search_model.go.

use ck_config::gostr::GoStr;

/// `ClaudeModelLacksToolSearch`: models that predate Anthropic tool search.
pub(crate) fn model_lacks(model: &str) -> bool {
    let model = crate::thinking::parse_suffix(model).model_name.trim().go_lower();
    let model = model.rsplit_once('/').map_or(model.as_str(), |(_, last)| last);
    let model = model.split_once('[').map_or(model, |(head, _)| head).trim();
    if model.is_empty() {
        return false;
    }
    matches!(
        model,
        "claude-opus-4"
            | "claude-opus-4-0"
            | "claude-opus-4-20250514"
            | "claude-opus-4-1"
            | "claude-opus-4-1-20250805"
            | "claude-sonnet-4"
            | "claude-sonnet-4-0"
            | "claude-sonnet-4-20250514"
    ) || ["claude-3", "claude-2", "claude-instant"]
        .iter()
        .any(|prefix| model.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go helps/claude_tool_search_model_test.go.
    #[test]
    fn legacy_models_lack_tool_search() {
        for model in [
            "claude-opus-4-1-20250805",
            "anthropic/claude-3-7-sonnet-20250219",
            "claude-sonnet-4-20250514(high)",
            "claude-sonnet-4[1m]",
            "CLAUDE-OPUS-4",
            "team/claude-opus-4-1",
            "claude-opus-4-0",
            "claude-sonnet-4-0",
            "claude-3-5-haiku-20241022",
            "claude-2.1",
            "claude-instant-1.2",
        ] {
            assert!(model_lacks(model), "{model}");
        }
        for model in [
            "claude-sonnet-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-5-20251101",
            "claude-opus-4-6",
            "claude-fable-5-1",
            "glm-4.6",
            "",
        ] {
            assert!(!model_lacks(model), "{model}");
        }
    }
}
