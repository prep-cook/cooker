//! The canonical pipeline (apply.go) and the executor entry point
//! (executor/helps/model_capabilities.go, helps/thinking.go).

use super::providers::{ApplyFn, applier};
use super::source::SourceReads;
use super::summary::{
    SummaryConfig, SummaryMode, apply_summary_config_for_model, apply_summary_config_for_provider,
    extract_explicit_summary_config, extract_summary_config, extract_translated_summary_config,
    strip_inferred_claude_summary_activation,
};
use super::validate::{is_budget_capable_provider, validate_config, wire_level};
use super::wire::{find_effort, normalize_native, normalize_updates, strip_effort};
use super::{
    Config, Error, LEVEL_AUTO, LEVEL_NONE, Mode, ModelCaps, convert_budget_to_level, convert_level_to_budget,
    extract_configuration_update_config, is_responses_format, is_user_defined_model, lookup_model_info,
    parse_level_suffix, parse_numeric_suffix, parse_special_suffix, parse_suffix, strip_configuration_updates,
    strip_responses_effort, strip_thinking_config, with_str,
};
use crate::gostr::GoStr;
use crate::json;

mod extract;
use extract::{effort_from_config, parse_suffix_to_config};
pub(in crate::thinking) use extract::{extract_codex_usage_config, extract_source_thinking_config};
pub use extract::{extract_reasoning_effort, extract_thinking_config, extract_translated_reasoning_effort};

/// Inputs to `helps.ApplyRequestThinking` besides the translated provider body.
pub struct RequestThinking<'a> {
    /// The request payload that was translated (`req.Payload`); `None` when it is the body.
    pub payload: Option<&'a [u8]>,
    /// The inbound body before interceptors (`opts.OriginalRequest`); `None` when it is the
    /// body.
    pub original: Option<&'a [u8]>,
    /// Requested model, possibly with a `(suffix)`.
    pub model: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub provider: &'a str,
    /// Capabilities bound to this attempt (Go `cliproxyauth.ResolvedModelInfo`), when
    /// the scheduler resolved an API-key or Home model definition.
    pub resolved: Option<Option<&'a ModelCaps>>,
    /// Whether a request translator is registered for `from -> to`
    /// (`sdktranslator.HasRequestTransformer`).
    pub has_request_transformer: bool,
    pub updates_changed: bool,
}

/// `helps.ApplyRequestThinking` on the translated provider `body`, which it edits and returns:
/// unchanged, in the same allocation, when the thinking leaves it as is.
pub fn apply_request_thinking(req: &RequestThinking<'_>, body: Vec<u8>) -> Result<Vec<u8>, Error> {
    let payload = req.payload.unwrap_or(&body);
    let original = match req.original.unwrap_or(&body) {
        [] => payload,
        original => original,
    };
    let summary = translated_request_summary_config(
        &body,
        payload,
        original,
        req.model,
        req.from,
        req.to,
        req.has_request_transformer,
    );
    let source = if payload.is_empty() { req.original } else { req.payload };
    run(body, source, req, summary)
}

/// `helps.ApplyThinkingWithSourcePayload`.
#[allow(clippy::too_many_arguments)]
pub fn apply_thinking_with_source_payload(
    body: &[u8],
    current_source: &[u8],
    original_source: &[u8],
    model: &str,
    from: &str,
    to: &str,
    provider: &str,
    has_request_transformer: bool,
) -> Result<Vec<u8>, Error> {
    let summary = translated_request_summary_config(
        body,
        current_source,
        original_source,
        model,
        from,
        to,
        has_request_transformer,
    );
    run(
        body.to_vec(),
        Some(b""),
        &RequestThinking {
            payload: None,
            original: None,
            model,
            from,
            to,
            provider,
            resolved: None,
            has_request_transformer,
            updates_changed: false,
        },
        summary,
    )
}

/// `helps.translatedRequestSummaryConfig`: the translated body wins, so a normalizer can
/// remove or rewrite the summary; the source is consulted only when the body lost the
/// intent or cannot represent it until the model-aware pass.
pub fn translated_request_summary_config(
    body: &[u8],
    current_source: &[u8],
    original_source: &[u8],
    model: &str,
    from: &str,
    to: &str,
    has_request_transformer: bool,
) -> SummaryConfig {
    let from = from.trim().go_lower();
    let to = to.trim().go_lower();
    let target = if from == to {
        extract_summary_config(body, &to)
    } else {
        extract_explicit_summary_config(body, &to)
    };
    if target.mode != SummaryMode::Unspecified {
        return target;
    }
    let current = extract_translated_summary_config(current_source, &from, &to);
    let original = extract_translated_summary_config(original_source, &from, &to);
    if current.mode == SummaryMode::Unspecified {
        return original;
    }
    if !has_request_transformer {
        return SummaryConfig::default();
    }
    let candidate = apply_summary_config_for_model(body, &to, model, current.clone());
    if extract_explicit_summary_config(&candidate, &to).mode != SummaryMode::Unspecified {
        return SummaryConfig::default();
    }
    current
}

/// The thinking pipeline on an owned `body`; `source` is `None` when it is the body itself.
pub(super) fn run(
    body: Vec<u8>,
    source: Option<&[u8]>,
    req: &RequestThinking<'_>,
    summary: SummaryConfig,
) -> Result<Vec<u8>, Error> {
    let RequestThinking {
        model,
        from,
        to,
        provider,
        resolved,
        updates_changed,
        ..
    } = *req;
    let target = to.trim().go_lower();
    let target = if target == "openai-response" { "codex" } else { &target };
    let mut provider = provider.trim().go_lower();
    if provider.is_empty() {
        provider = target.to_owned();
    }
    let from = from.trim().go_lower();
    let from = if from.is_empty() { target } else { &from };
    let suffix = parse_suffix(model);
    let base = &suffix.model_name;
    let resolved_flag = resolved.is_some();
    let caps;
    let info = match resolved {
        Some(info) => info,
        None => {
            caps = lookup_model_info(base, &provider);
            caps.as_ref()
        }
    };

    let apply_fn = applier(target);
    let reads = SourceReads {
        source: source.unwrap_or(&body),
        body: &body,
        from,
        target,
    }
    .read(&suffix, updates_changed, resolved_flag, info, apply_fn.is_some());
    let response_target = target == "codex" || target == "xai";
    let supports_updates = info.is_some_and(|i| i.support_configuration_update);
    let mut body = body;
    if response_target && !supports_updates {
        body = strip_configuration_updates(body);
    }
    let native_responses = response_target && is_responses_format(from) && supports_updates;

    let Some(apply_fn) = apply_fn.filter(|_| !reads.keeps_update) else {
        return Ok(body);
    };
    if native_responses {
        if !suffix.has_suffix {
            return Ok(normalize_native(body, target, info));
        }
        normalize_updates(&mut body, info);
    }

    let destination = Destination {
        info,
        base,
        from,
        target,
        provider: &provider,
        apply_fn,
    };
    let unknown_suffix =
        suffix.has_suffix && !suffix.raw_suffix.is_empty() && !parse_suffix_to_config(&suffix.raw_suffix).is_set();
    let body = destination.finish(body, source, &suffix, reads, native_responses, summary)?;
    Ok(if unknown_suffix {
        strip_effort(body, target)
    } else {
        body
    })
}

#[derive(Clone, Copy)]
struct Destination<'a> {
    info: Option<&'a ModelCaps>,
    base: &'a str,
    from: &'a str,
    target: &'a str,
    provider: &'a str,
    apply_fn: ApplyFn,
}

impl Destination<'_> {
    fn finish(
        self,
        mut body: Vec<u8>,
        source: Option<&[u8]>,
        suffix: &super::SuffixResult,
        reads: super::source::Read,
        native_responses: bool,
        summary: SummaryConfig,
    ) -> Result<Vec<u8>, Error> {
        let (info, from, target) = (self.info, self.from, self.target);
        if target == "openai" && from == target && chat_needs_wire_check(&body) {
            body = normalize_native(body, target, info);
            if !suffix.has_suffix {
                return Ok(self.summarize(body, self.base, summary));
            }
        }
        let user_defined = is_user_defined_model(info);
        let suffix_config = parse_suffix_to_config(&suffix.raw_suffix);
        let config = if suffix.has_suffix {
            suffix_config
        } else if reads.config.is_set() {
            reads.config
        } else if reads.thinking.is_set() {
            reads.thinking
        } else {
            let mut config = extract_thinking_config(&body, if user_defined { from } else { target });
            if !config.is_set() && from != target && user_defined {
                config = extract_thinking_config(&body, target);
            }
            config
        };
        if user_defined {
            return if matches!(target, "openai" | "codex" | "xai")
                && explicit_auto(suffix, source.unwrap_or(&body), from)
            {
                self.apply_user_defined(body, Config::default(), native_responses, summary)
                    .map(|body| strip_effort(body, target))
            } else {
                self.apply_user_defined(body, config, native_responses, summary)
            };
        }
        let info = info.expect("user-defined handles None");
        if info.user_defined && config.is_set() && uses_budget(&config, suffix, &body, source, self) {
            // Declared effort limits do not change how configured models handle token budgets.
            let caps = ModelCaps {
                explicit_thinking: false,
                ..info.clone()
            };
            return Destination {
                info: Some(&caps),
                ..self
            }
            .apply_user_defined(body, config, native_responses, summary);
        }
        if info.thinking.is_none() {
            let config = extract_thinking_config(&body, target);
            if config.is_set() || summary.mode != SummaryMode::Unspecified {
                return Ok(if matches!(target, "codex" | "xai") {
                    strip_responses_effort(body)
                } else {
                    strip_thinking_config(body, target)
                });
            }
            return Ok(body);
        }
        self.apply_registered(
            body,
            config,
            suffix.has_suffix,
            native_responses,
            reads.summary_enabled,
            summary,
        )
    }

    fn summarize(&self, body: Vec<u8>, model: &str, summary: SummaryConfig) -> Vec<u8> {
        apply_summary_config_for_provider(body, self.target, model, self.provider, self.info, summary)
    }

    fn apply_registered(
        &self,
        mut body: Vec<u8>,
        config: Config,
        has_suffix: bool,
        native_responses: bool,
        summary_enabled: bool,
        summary: SummaryConfig,
    ) -> Result<Vec<u8>, Error> {
        let (info, from, target) = (self.info, self.from, self.target);
        if !config.is_set() {
            if native_responses {
                return Ok(body);
            }
            if summary_enabled {
                body = strip_inferred_claude_summary_activation(body, info);
            }
            return Ok(self.summarize(body, self.base, summary));
        }
        let requested_off = config.mode == Mode::None || (config.mode == Mode::Budget && config.budget == 0);
        let validated = match validate_config(config, info, from, target, has_suffix) {
            // Copilot uses the model's default when the requested effort cannot be mapped.
            Err(_) if self.provider == "copilot" => return Ok(strip_thinking_config(body, target)),
            result => result?,
        };
        if !validated.is_set() {
            return Ok(strip_effort(body, target));
        }
        let mut applied = (self.apply_fn)(body, &validated, info)?;
        if fully_disabled(&validated) || native_responses {
            return Ok(applied);
        }
        let mut summary = summary;
        if target == "claude" && requested_off {
            // The model cannot turn thinking off, so validation fell back to its lowest
            // level: drop a stale block_binding and keep the caller's intent of seeing no
            // thinking, since without an explicit omitted display cloaking would add
            // progress updates (Go ad9e456d).
            applied = super::without(applied, "thinking.block_binding");
            summary = SummaryConfig {
                mode: SummaryMode::Disabled,
                ..Default::default()
            };
        }
        Ok(self.summarize(applied, self.base, summary))
    }

    fn apply_user_defined(
        &self,
        body: Vec<u8>,
        config: Config,
        native_responses: bool,
        summary: SummaryConfig,
    ) -> Result<Vec<u8>, Error> {
        let model_id = self.info.map_or(self.base, |i| i.id.as_str());
        if !config.is_set() {
            return Ok(self.summarize(body, model_id, summary));
        }
        let config = normalize_user_defined_config(config, self.target);
        if !config.is_set() {
            return Ok(strip_effort(body, self.target));
        }
        let applied = (self.apply_fn)(body, &config, self.info)?;
        if fully_disabled(&config) || native_responses {
            return Ok(applied);
        }
        Ok(self.summarize(applied, model_id, summary))
    }
}

fn chat_needs_wire_check(body: &[u8]) -> bool {
    json::get(body, "reasoning.effort").kind == json::Kind::String
        || find_effort(body, "openai", |effort| effort.trim().eq_ignore_ascii_case("auto"))
}

fn explicit_auto(suffix: &super::SuffixResult, source: &[u8], from: &str) -> bool {
    if suffix.has_suffix {
        suffix.raw_suffix.eq_ignore_ascii_case("auto")
    } else {
        find_effort(source, from, |effort| effort.trim().eq_ignore_ascii_case("auto"))
    }
}

fn uses_budget(
    config: &Config,
    suffix: &super::SuffixResult,
    body: &[u8],
    source: Option<&[u8]>,
    dest: Destination<'_>,
) -> bool {
    if suffix.has_suffix {
        return parse_numeric_suffix(&suffix.raw_suffix).is_some() || suffix.raw_suffix == "-1";
    }
    config.mode == Mode::Budget
        || matches!(config.mode, Mode::None | Mode::Auto)
            && !find_effort(body, dest.target, |_| true)
            && !find_effort(source.unwrap_or(body), dest.from, |_| true)
}

fn fully_disabled(config: &Config) -> bool {
    config.mode == Mode::None && config.budget == 0 && config.level.is_empty()
}

fn normalize_user_defined_config(mut config: Config, to: &str) -> Config {
    if config.mode != Mode::Level {
        return config;
    }
    if config.level == LEVEL_AUTO {
        return if is_budget_capable_provider(to) && to != "claude" {
            Config::budget(-1)
        } else {
            config
        };
    }
    let Some(level) = wire_level(&config.level, &[]) else {
        return Config::default();
    };
    if to != "claude"
        && is_budget_capable_provider(to)
        && let Some(budget) = convert_level_to_budget(level)
    {
        return Config::budget(budget);
    }
    if level != config.level {
        config.level = level.into();
    }
    config
}

/// `HasThinkingSuffix`: the model carries a suffix that parses to a thinking config.
pub fn has_thinking_suffix(model: &str) -> bool {
    let suffix = parse_suffix(model);
    suffix.has_suffix && parse_suffix_to_config(&suffix.raw_suffix).is_set()
}

/// `StripConfigurationUpdates`: drops `configuration_update` input items, reasoning untouched.
pub fn strip_configuration_update_items(body: &[u8]) -> Vec<u8> {
    strip_configuration_updates(body.to_vec())
}

/// `CollapseConfigurationUpdates`: drops `configuration_update` input items and, unless
/// `keep_top_level_effort`, sets the last item's effort as the top-level `reasoning.effort`.
pub fn collapse_configuration_updates(body: Vec<u8>, keep_top_level_effort: bool) -> Vec<u8> {
    // Read the effort before the items that carry it are dropped.
    let effort = if keep_top_level_effort {
        String::new()
    } else {
        effort_from_config(&extract_configuration_update_config(&body))
    };
    let updated = strip_configuration_updates(body);
    if effort.is_empty() {
        return updated;
    }
    with_str(updated, "reasoning.effort", &effort)
}
