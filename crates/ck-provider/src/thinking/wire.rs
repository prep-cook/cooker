//! Effort fields that must be checked without replaying the request's thinking rules.

use std::borrow::Borrow;

use super::providers::applier;
use super::validate::{validate_config, wire_level};
use super::{Config, Mode, ModelCaps, is_empty_object, is_user_defined_model, lookup_model_info, split_suffix};
use crate::json::{self, Kind};
use crate::payload::Rules;

/// Check the shaped body without reapplying the suffix over a payload override.
pub(crate) fn normalize_after_payload_rules<C: Borrow<ModelCaps>>(
    rules: &Rules,
    body: Vec<u8>,
    model: &str,
    target: &str,
    provider: &str,
    resolved: impl FnOnce() -> Option<C>,
) -> Vec<u8> {
    if !rules.has_rules() {
        return body;
    }
    let caps = resolved();
    normalize_wire_efforts(body, model, target, provider, caps.as_ref().map(Borrow::borrow))
}

pub(crate) fn normalize_wire_efforts(
    body: Vec<u8>,
    model: &str,
    target: &str,
    provider: &str,
    resolved: Option<&ModelCaps>,
) -> Vec<u8> {
    let target = if target == "openai-response" { "codex" } else { target };
    let looked_up;
    let info = match resolved {
        Some(info) => Some(info),
        None => {
            looked_up = lookup_model_info(split_suffix(model).0, provider);
            looked_up.as_ref()
        }
    };
    normalize_native(body, target, info)
}

pub(super) fn normalize_native(mut body: Vec<u8>, target: &str, info: Option<&ModelCaps>) -> Vec<u8> {
    body = normalize_top_effort(body, target, info);
    if matches!(target, "codex" | "xai") && info.is_some_and(|i| i.support_configuration_update) {
        normalize_updates(&mut body, info);
    }
    body
}

fn normalize_top_effort(mut body: Vec<u8>, target: &str, info: Option<&ModelCaps>) -> Vec<u8> {
    for &path in effort_paths(target) {
        let value = json::get(&body, path);
        if value.kind != Kind::String {
            continue;
        }
        let effort = value.str();
        let config = wire_config(&effort, target, info);
        if !config.is_set() || config.mode == Mode::Auto && matches!(target, "claude" | "openai" | "codex" | "xai") {
            delete_effort(&mut body, path);
        } else if !unchanged(&config, &effort, target) {
            if matches!(target, "openai" | "claude") && config.mode == Mode::Level {
                json::set_str(&mut body, path, &config.level);
            } else if target == "openai" && config.mode == Mode::None {
                json::set_str(&mut body, path, responses_level(&config).unwrap_or("none"));
            } else {
                let apply = applier(target).expect("effort paths have an applier");
                body = apply(body, &config, info).expect("effort appliers do not fail");
            }
        }
        if target != "openai" {
            break;
        }
    }
    body
}

fn unchanged(config: &Config, effort: &str, target: &str) -> bool {
    match config.mode {
        Mode::Level => config.level == effort || target == "gemini" && effort.eq_ignore_ascii_case(&config.level),
        Mode::None => matches!(target, "openai" | "codex" | "xai") && effort == "none" && config.level.is_empty(),
        _ => false,
    }
}

fn wire_config(effort: &str, target: &str, info: Option<&ModelCaps>) -> Config {
    let effort = effort.trim().to_ascii_lowercase();
    let config = match effort.as_str() {
        "none" => Config::none(),
        "auto" if matches!(target, "openai" | "claude") => return Config::default(),
        "auto" => Config::auto(),
        _ => Config::level(effort),
    };
    if !is_user_defined_model(info) {
        let Some(support) = info.and_then(|info| info.thinking.as_ref()) else {
            return Config::default();
        };
        // A native Messages effort is independent of the manual thinking budget.
        if target != "claude" || config.mode != Mode::Level || !support.levels.is_empty() {
            return validate_config(config, info, target, target, false).expect("effort has no strict budget");
        }
    }
    match config.mode {
        Mode::Level => wire_level(&config.level, &[]).map_or_else(Config::default, Config::level),
        _ => config,
    }
}

fn responses_level(config: &Config) -> Option<&str> {
    match config.mode {
        Mode::Level => Some(&config.level),
        Mode::None if config.level.is_empty() => Some("none"),
        Mode::None => Some(&config.level),
        _ => None,
    }
}

pub(super) fn normalize_updates(body: &mut Vec<u8>, info: Option<&ModelCaps>) {
    let input = json::get(body, "input");
    if !input.is_array() {
        return;
    }
    let mut out = Vec::new();
    let mut copied = 0;
    input.each(|_, item| {
        if item.get("type").str() != "configuration_update" {
            return true;
        }
        let effort = item.get("reasoning.effort");
        if effort.kind != Kind::String {
            return true;
        }
        let effort = effort.str();
        let config = wire_config(&effort, "codex", info);
        if unchanged(&config, &effort, "codex") {
            return true;
        }
        let mut edited = item.raw().to_vec();
        if let Some(level) = responses_level(&config).filter(|_| config.is_set()) {
            json::set_str(&mut edited, "reasoning.effort", level);
        } else {
            json::delete(&mut edited, "reasoning.effort");
        }
        out.extend_from_slice(&body[copied..item.index]);
        out.extend_from_slice(&edited);
        copied = item.index + item.raw().len();
        true
    });
    if copied != 0 {
        out.extend_from_slice(&body[copied..]);
        *body = out;
    }
}

pub(super) fn strip_effort(mut body: Vec<u8>, target: &str) -> Vec<u8> {
    for path in effort_paths(target) {
        delete_effort(&mut body, path);
    }
    body
}

fn delete_effort(body: &mut Vec<u8>, path: &str) {
    if json::delete(body, path)
        && let Some((parent @ ("reasoning" | "output_config"), _)) = path.rsplit_once('.')
        && is_empty_object(body, parent)
    {
        json::delete(body, parent);
    }
}

pub(super) fn find_effort(body: &[u8], target: &str, matches: impl Fn(&str) -> bool) -> bool {
    effort_paths(target).iter().any(|path| {
        let effort = json::get(body, path);
        effort.kind == Kind::String && matches(&effort.str())
    })
}

fn effort_paths(target: &str) -> &[&str] {
    match target {
        "codex" | "xai" | "openai-response" => &["reasoning.effort"],
        "openai" => &["reasoning_effort", "reasoning.effort"],
        "claude" => &["output_config.effort"],
        "gemini" => &[
            "generationConfig.thinkingConfig.thinkingLevel",
            "generationConfig.thinkingConfig.thinking_level",
        ],
        "antigravity" => &[
            "request.generationConfig.thinkingConfig.thinkingLevel",
            "request.generationConfig.thinkingConfig.thinking_level",
        ],
        "interactions" => &["generation_config.thinking_level", "generation_config.thinkingLevel"],
        "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com" => &["thinking.effort", "reasoning_effort"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_updates_change_only_unsupported_efforts() {
        let mut body = br#"{ "input": [
            { "type": "configuration_update", "reasoning": {"effort":"persistent","summary":"auto"} },
            { "type": "message", "content": [] },
            { "type": "configuration_update", "reasoning": { "effort": "low" } },
            { "type": "configuration_update", "reasoning": { "effort": "bogus", "summary": "auto" } },
            { "type": "configuration_update", "reasoning": {"effort":"auto"} }
        ], "store": false }"#
            .to_vec();
        let info = lookup_model_info("gpt-6.2-sol", "codex").unwrap();
        normalize_updates(&mut body, Some(&info));
        assert_eq!(
            body,
            br#"{ "input": [
            { "type": "configuration_update", "reasoning": {"effort":"max","summary":"auto"} },
            { "type": "message", "content": [] },
            { "type": "configuration_update", "reasoning": { "effort": "low" } },
            { "type": "configuration_update", "reasoning": { "summary": "auto" } },
            { "type": "configuration_update", "reasoning": {"effort":"medium"} }
        ], "store": false }"#
        );
        let ptr = body.as_ptr();
        normalize_updates(&mut body, Some(&info));
        assert_eq!(body.as_ptr(), ptr);
    }
}
