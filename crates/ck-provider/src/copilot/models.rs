//! Project the account's directory onto the supported presets. A missing directory and
//! a directory with no eligible models are different: only the former uses the presets.

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::endpoint::Endpoint;
use crate::copilot_auth::USER_AGENT;
use crate::proxy::{GoHeaders, read_all, request_once};
use crate::registry::{ThinkingSupport, dynamic::Spec};

const MAX_BYTES: usize = 8 << 20;
const MAX_MODELS: usize = 512;

pub(super) async fn fetch(client: wreq::Client, url: String, token: String) -> Option<Vec<Spec>> {
    let mut headers = GoHeaders::new();
    headers.set("Accept", "application/json");
    headers.set("Authorization", format!("Bearer {token}"));
    headers.set("User-Agent", USER_AGENT);
    headers.set("Editor-Version", "copilot-cli/1.0.117");
    headers.set("Copilot-Integration-Id", "copilot-sdk");
    headers.set("X-GitHub-Api-Version", "2026-09-21");
    let timeout = Duration::from_secs(30);
    let response = request_once(&client, wreq::Method::GET, &url, headers, None, Some(timeout))
        .await
        .ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let bytes = read_all(response.body, MAX_BYTES + 1, false).await.ok()?;
    parse(&bytes)
}

#[derive(Deserialize)]
struct Directory {
    #[serde(deserialize_with = "entries")]
    data: HashMap<String, Model>,
}

/// Decode entries independently and stop before allocating an oversized directory.
fn entries<'de, D: serde::Deserializer<'de>>(d: D) -> Result<HashMap<String, Model>, D::Error> {
    struct Entries;
    impl<'de> serde::de::Visitor<'de> for Entries {
        type Value = HashMap<String, Model>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an array of models")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut models = HashMap::new();
            for _ in 0..MAX_MODELS {
                let Some(item) = seq.next_element::<&RawValue>()? else {
                    return Ok(models);
                };
                if let Ok(model) = serde_json::from_str::<Model>(item.get()) {
                    models.entry(format!("copilot/{}", model.id)).or_insert(model);
                }
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom("too many models"));
            }
            Ok(models)
        }
    }
    d.deserialize_seq(Entries)
}

fn parse(bytes: &[u8]) -> Option<Vec<Spec>> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let mut directory: Directory = serde_json::from_slice(bytes).ok()?;
    let presets = crate::registry::pinned().channel(super::PROVIDER);
    Some(
        presets
            .iter()
            .filter_map(|preset| {
                let model = directory.data.remove(&preset.id)?;
                model.project(Spec::from_static(preset))
            })
            .collect(),
    )
}

#[derive(Deserialize)]
struct Model {
    id: String,
    name: Option<String>,
    model_picker_enabled: Option<bool>,
    supported_endpoints: Option<Vec<String>>,
    #[serde(default)]
    policy: Policy,
    #[serde(default)]
    capabilities: Capabilities,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Policy {
    state: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Capabilities {
    #[serde(rename = "type")]
    kind: String,
    supports: Supports,
    limits: Limits,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Limits {
    max_context_window_tokens: u32,
    max_prompt_tokens: u32,
    max_output_tokens: u32,
    max_non_streaming_output_tokens: u32,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Supports {
    vision: bool,
    thinking: Option<bool>,
    reasoning_effort: Option<Effort>,
    adaptive_thinking: Option<Adaptive>,
    min_thinking_budget: u32,
    max_thinking_budget: u32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Effort {
    Enabled(bool),
    Levels(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Adaptive {
    Enabled(bool),
    Mode(String),
}

impl Model {
    fn project(self, mut spec: Spec) -> Option<Spec> {
        if self.model_picker_enabled == Some(false)
            || !matches!(self.policy.state.as_str(), "" | "enabled")
            || !matches!(self.capabilities.kind.as_str(), "" | "chat")
        {
            return None;
        }
        let preset = spec.supported_endpoints.first().cloned();
        if let Some(paths) = self.supported_endpoints {
            spec.supported_endpoints = paths;
        }
        Endpoint::choose(spec.supported_endpoints.iter().map(String::as_str), "")?;
        if let Some(name) = self.name.filter(|name| !name.is_empty()) {
            spec.display_name = name;
        }
        let limits = self.capabilities.limits;
        spec.context_length = limits.max_context_window_tokens.into();
        spec.input_token_limit = limits.max_prompt_tokens.into();
        spec.max_non_streaming_output_tokens = limits.max_non_streaming_output_tokens;
        if limits.max_output_tokens > 0 {
            spec.output_token_limit = limits.max_output_tokens.into();
            spec.max_completion_tokens = spec.output_token_limit;
        }
        spec.supported_input_modalities = vec!["text".into()];
        let supports = self.capabilities.supports;
        if supports.vision {
            spec.supported_input_modalities.push("image".into());
        }
        let defaults = preset
            .filter(|path| spec.supported_endpoints.contains(path))
            .zip(spec.thinking);
        let messages = spec.supported_endpoints.iter().any(|p| p == Endpoint::Messages.path());
        spec.thinking = supports.reasoning(defaults, messages, &self.id);
        Some(spec)
    }
}

impl Supports {
    fn reasoning(self, preset: Option<(String, ThinkingSupport)>, messages: bool, id: &str) -> Option<ThinkingSupport> {
        if self.thinking == Some(false) {
            return None;
        }
        let (path, preset) = preset.unwrap_or_default();
        // A true flag confirms support without relaxing a preset that only takes levels.
        let levels_only =
            path == Endpoint::Messages.path() && !preset.levels.is_empty() && preset.min == 0 && preset.max == 0;
        let mut levels = match self.reasoning_effort {
            Some(Effort::Levels(mut levels)) => {
                if matches!(id, "gemini-4-neon" | "gemini-4-hydrogen") && !preset.levels.is_empty() {
                    levels.retain(|level| preset.levels.contains(level));
                }
                levels
            }
            Some(Effort::Enabled(false)) => Vec::new(),
            Some(Effort::Enabled(true)) if preset.levels.is_empty() => defaults(),
            None if preset.levels.is_empty()
                && matches!(
                    &self.adaptive_thinking,
                    Some(Adaptive::Enabled(true) | Adaptive::Mode(_))
                ) =>
            {
                defaults()
            }
            _ => preset.levels,
        };
        let (mut min, mut max) = (self.min_thinking_budget.into(), self.max_thinking_budget.into());
        let mut zero_allowed = levels.iter().any(|level| level == "none");
        if messages {
            zero_allowed = match self.adaptive_thinking {
                Some(Adaptive::Enabled(false)) => {
                    levels.clear();
                    true
                }
                Some(Adaptive::Mode(mode)) if mode == "unsupported" => {
                    levels.clear();
                    true
                }
                Some(Adaptive::Mode(mode)) if matches!(mode.as_str(), "required" | "adaptive_only") => {
                    (min, max) = (0, 0);
                    mode == "required"
                }
                Some(Adaptive::Mode(mode)) if mode == "optional" => true,
                _ if levels_only => {
                    (min, max) = (0, 0);
                    preset.zero_allowed
                }
                _ => preset.zero_allowed || levels.is_empty(),
            };
        }
        (!levels.is_empty() || (messages && max > 0)).then_some(ThinkingSupport {
            min,
            max,
            levels,
            zero_allowed,
            ..Default::default()
        })
    }
}

fn defaults() -> Vec<String> {
    ["low", "medium", "high"].map(str::to_owned).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_modes_override_or_keep_the_bundled_budget_policy() {
        use serde_json::json;

        for (mode, manual, zero) in [
            (None, false, false),
            (Some(json!(true)), false, false),
            (Some(json!("required")), false, true),
            (Some(json!("adaptive_only")), false, false),
            (Some(json!("optional")), true, true),
            (Some(json!(false)), true, true),
        ] {
            let mut supports = json!({"min_thinking_budget":1024,"max_thinking_budget":8192});
            if let Some(value) = &mode {
                supports["adaptive_thinking"] = value.clone();
            }
            let list = json!({"data":[{"id":"claude-sonnet-5.5","capabilities":{"supports":supports}}]});
            let models = parse(list.to_string().as_bytes()).unwrap();
            let thinking = models[0].thinking.as_ref().unwrap();
            let expected = if manual { (1024, 8192) } else { (0, 0) };
            assert_eq!((thinking.min, thinking.max), expected, "{mode:?}");
            assert_eq!(thinking.zero_allowed, zero, "{mode:?}");
            assert_eq!(thinking.levels.is_empty(), mode == Some(json!(false)), "{mode:?}");
        }
    }

    #[test]
    fn chat_levels_do_not_rule_out_a_messages_budget() {
        let list = br#"{"data":[{"id":"gemini-4-argon","supported_endpoints":["/chat/completions","/v1/messages"],
            "capabilities":{"supports":{"adaptive_thinking":true,"max_thinking_budget":8192}}}]}"#;
        let models = parse(list).unwrap();
        assert_eq!(models[0].thinking.as_ref().unwrap().max, 8192);
    }

    #[test]
    fn a_preset_without_a_default_endpoint_needs_the_accounts_route() {
        let bare = br#"{"data":[{"id":"claude-opus-5"}]}"#;
        assert!(parse(bare).unwrap().is_empty());
        let routed = br#"{"data":[{"id":"claude-opus-5","supported_endpoints":["/v1/messages"]}]}"#;
        assert_eq!(parse(routed).unwrap()[0].id, "copilot/claude-opus-5");
    }

    #[test]
    fn an_oversized_or_invalid_directory_is_not_an_empty_list() {
        let mut bytes = br#"{"data":[]}"#.to_vec();
        assert_eq!(parse(&bytes), Some(Vec::new()));
        bytes.resize(MAX_BYTES + 1, b' ');
        assert!(parse(&bytes).is_none());
        let too_many = format!(r#"{{"data":[{}null]}}"#, "null,".repeat(MAX_MODELS));
        assert!(parse(too_many.as_bytes()).is_none());
        assert!(parse(br#"{"data":null}"#).is_none());
        assert!(parse(br#"{}"#).is_none());
    }
}
