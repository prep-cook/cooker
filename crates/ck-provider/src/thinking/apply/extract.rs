//! Reading the thinking config out of a request body.

use super::*;

pub(in crate::thinking) fn extract_source_thinking_config(body: &[u8], provider: &str, target: &str) -> Config {
    let provider = provider.trim().go_lower();
    match provider.as_str() {
        "openai-response" => extract_codex_config(body),
        "claude" if target != "claude" && json::valid(body) => extract_claude_config(body, true),
        _ => extract_thinking_config(body, &provider),
    }
}

/// `parseSuffixToConfig`: special values, then levels, then budgets.
pub(super) fn parse_suffix_to_config(raw: &str) -> Config {
    match parse_special_suffix(raw) {
        Some(Mode::None) => return Config::none(),
        Some(Mode::Auto) => return Config::auto(),
        _ => {}
    }
    if let Some(level) = parse_level_suffix(raw) {
        return Config::level(level);
    }
    match parse_numeric_suffix(raw) {
        Some(0) => Config::none(),
        Some(budget) => Config::budget(budget),
        None => Config::default(),
    }
}

/// `extractThinkingConfig`: the canonical config a provider body carries.
pub fn extract_thinking_config(body: &[u8], provider: &str) -> Config {
    if body.is_empty() || !json::valid(body) {
        return Config::default();
    }
    match provider {
        "claude" => extract_claude_config(body, false),
        "gemini" | "antigravity" => extract_gemini_config(body, provider),
        "interactions" => extract_interactions_config(body),
        "openai" => extract_openai_config(body),
        "codex" | "xai" => extract_codex_config(body),
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => extract_kimi_config(body),
        _ => Config::default(),
    }
}

/// `ExtractReasoningEffort`: the source request's effort for usage reporting.
pub fn extract_reasoning_effort(body: &[u8], provider: &str, model: &str) -> String {
    let provider = provider.trim().go_lower();
    if is_responses_format(&provider) {
        let effort = effort_from_config(&extract_configuration_update_config(body));
        if !effort.is_empty() {
            return effort;
        }
    }
    let suffix = parse_suffix(model);
    if suffix.has_suffix {
        let effort = effort_from_config(&parse_suffix_to_config(&suffix.raw_suffix));
        if !effort.is_empty() {
            return effort;
        }
    }
    let mut config = extract_for_usage(body, &provider);
    if !config.is_set() && (provider == "openai-response" || provider == "openai") {
        config = extract_codex_usage_config(body);
    }
    effort_from_config(&config)
}

/// `ExtractTranslatedReasoningEffort`: the final provider payload's effort.
pub fn extract_translated_reasoning_effort(body: &[u8], provider: &str) -> String {
    let provider = provider.trim().go_lower();
    let mut config = extract_for_usage(body, &provider);
    if !config.is_set() && (provider == "openai" || provider == "openai-response") {
        config = extract_codex_usage_config(body);
        if !config.is_set() {
            config = extract_openai_config(body);
        }
    }
    effort_from_config(&config)
}

fn extract_for_usage(body: &[u8], provider: &str) -> Config {
    match provider.trim().go_lower().as_str() {
        "codex" | "xai" | "openai-response" => extract_codex_usage_config(body),
        // between_tools is how claude-sonnet-5-5 turns thinking off.
        "claude" if json::get(body, "thinking.type").str() == "between_tools" => Config::none(),
        p => extract_thinking_config(body, p),
    }
}

pub(super) fn effort_from_config(config: &Config) -> String {
    if !config.is_set() {
        return String::new();
    }
    match config.mode {
        Mode::None => LEVEL_NONE.into(),
        Mode::Auto => LEVEL_AUTO.into(),
        Mode::Level => config.level.trim().go_lower(),
        Mode::Budget => convert_budget_to_level(config.budget).unwrap_or_default().into(),
    }
}

fn level_or_special(value: &str) -> Config {
    match value {
        "none" => Config::none(),
        "auto" => Config::auto(),
        _ => Config::level(value),
    }
}

fn budget_config(value: i64) -> Config {
    match value {
        0 => Config::none(),
        -1 => Config::auto(),
        _ => Config::budget(value),
    }
}

/// Claude: `thinking.type` disabled wins, adaptive uses `output_config.effort`, then
/// `thinking.budget_tokens`, then enabled with effort or auto.
fn extract_claude_config(body: &[u8], translated: bool) -> Config {
    let kind = json::get(body, "thinking.type").str().into_owned();
    let effort = || {
        let effort = json::get(body, "output_config.effort");
        (effort.kind == json::Kind::String).then(|| effort.str().trim().go_lower())
    };
    if kind == "disabled" {
        return Config::none();
    }
    if kind == "adaptive" || kind == "auto" {
        return match effort() {
            Some(value) if value.is_empty() => Config::default(),
            Some(value) => level_or_special(&value),
            None => Config::default(),
        };
    }
    let budget = json::get(body, "thinking.budget_tokens");
    // Other protocols need an off setting when neither effort nor budget is supplied.
    if kind == "between_tools" && translated {
        if let Some(value) = effort().filter(|v| !v.is_empty()) {
            return level_or_special(&value);
        }
        if !budget.exists() {
            return Config::none();
        }
    }
    if budget.exists() {
        return budget_config(budget.int());
    }
    if kind == "enabled" {
        if let Some(value) = effort().filter(|v| !v.is_empty()) {
            return level_or_special(&value);
        }
        return Config::auto();
    }
    match effort().filter(|v| !v.is_empty()) {
        Some(value) => level_or_special(&value),
        None => Config::default(),
    }
}

/// Gemini/Antigravity: `thinkingLevel` (Gemini 3) before `thinkingBudget` (2.5).
fn extract_gemini_config(body: &[u8], provider: &str) -> Config {
    let prefix = if provider == "antigravity" {
        "request.generationConfig.thinkingConfig"
    } else {
        "generationConfig.thinkingConfig"
    };
    for key in ["thinkingLevel", "thinking_level"] {
        let path = format!("{prefix}.{key}");
        let level = json::get(body, &path);
        if level.exists() {
            return level_or_special(&level.str().trim().go_lower());
        }
    }
    for key in ["thinkingBudget", "thinking_budget"] {
        let path = format!("{prefix}.{key}");
        let budget = json::get(body, &path);
        if budget.exists() {
            return budget_config(budget.int());
        }
    }
    Config::default()
}

fn extract_interactions_config(body: &[u8]) -> Config {
    for path in [
        "generation_config.thinking_level",
        "generation_config.thinkingLevel",
        "generation_config.thinking_config.thinking_level",
        "generation_config.thinking_config.thinkingLevel",
        "generation_config.thinkingConfig.thinking_level",
        "generation_config.thinkingConfig.thinkingLevel",
    ] {
        let level = json::get(body, path);
        if level.exists() {
            return level_or_special(&level.str().trim().go_lower());
        }
    }
    for path in [
        "generation_config.thinking_budget",
        "generation_config.thinkingBudget",
        "generation_config.thinking_config.thinking_budget",
        "generation_config.thinking_config.thinkingBudget",
        "generation_config.thinkingConfig.thinking_budget",
        "generation_config.thinkingConfig.thinkingBudget",
    ] {
        let budget = json::get(body, path);
        if budget.exists() {
            return budget_config(budget.int());
        }
    }
    Config::default()
}

fn extract_openai_config(body: &[u8]) -> Config {
    let effort = json::get(body, "reasoning_effort");
    if !effort.exists() {
        return Config::default();
    }
    let value = effort.str();
    if value == "none" {
        Config::none()
    } else {
        Config::level(value)
    }
}

/// Kimi: native `thinking` fields win over `reasoning_effort`.
fn extract_kimi_config(body: &[u8]) -> Config {
    let kind = json::get(body, "thinking.type");
    if kind.exists() {
        match kind.str().trim().go_lower().as_str() {
            "disabled" => return Config::none(),
            "enabled" if !json::get(body, "thinking.effort").exists() => return Config::default(),
            _ => {}
        }
    }
    let effort = json::get(body, "thinking.effort");
    if effort.exists() {
        let value = effort.str().trim().go_lower();
        return if value.is_empty() {
            Config::default()
        } else {
            level_or_special(&value)
        };
    }
    if kind.exists() {
        return Config::default();
    }
    extract_openai_config(body)
}

fn extract_codex_config(body: &[u8]) -> Config {
    let effort = json::get(body, "reasoning.effort");
    if !effort.exists() {
        return Config::default();
    }
    let value = effort.str();
    if value == "none" {
        Config::none()
    } else {
        Config::level(value)
    }
}

pub(in crate::thinking) fn extract_codex_usage_config(body: &[u8]) -> Config {
    if body.is_empty() || !json::valid(body) {
        return Config::default();
    }
    let config = extract_configuration_update_config(body);
    if config.is_set() {
        return config;
    }
    extract_codex_config(body)
}
