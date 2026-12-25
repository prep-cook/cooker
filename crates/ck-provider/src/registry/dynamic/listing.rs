//! Provider-declared metadata presence, independent of the inference contract.

use super::Spec;
use crate::registry::ModelInfo;
use serde_json::{Map, Value};

// Typed defaults cannot distinguish an omitted capability from an explicit 0 or [].
const KEYS: &[&str] = &[
    "context_length",
    "inputTokenLimit",
    "max_completion_tokens",
    "outputTokenLimit",
    "supportedInputModalities",
    "supportedOutputModalities",
];

pub(super) fn listing_presence(raw: &Map<String, Value>, names: &[(&str, &str)]) -> u8 {
    KEYS.iter().enumerate().fold(0, |bits, (i, key)| {
        let source = names
            .iter()
            .find(|(dest, _)| dest == key)
            .map_or(*key, |(_, source)| *source);
        bits | (u8::from(raw.contains_key(source)) << i)
    })
}

impl Spec {
    /// `@self` inputs for client presentation; never passed to inference or routing.
    pub fn listing_info(&self) -> ModelInfo {
        let numeric = [
            self.context_length,
            self.input_token_limit,
            self.max_completion_tokens,
            self.output_token_limit,
        ];
        let modalities = [&self.supported_input_modalities, &self.supported_output_modalities];
        let mut raw = Map::new();
        let declared = |i| self.listing_presence & (1_u8 << i) != 0;
        for (i, count) in numeric.into_iter().enumerate() {
            if count != 0 || declared(i) {
                raw.insert(KEYS[i].into(), count.into());
            }
        }
        for (i, list) in modalities.into_iter().enumerate() {
            if !list.is_empty() || declared(i + numeric.len()) {
                raw.insert(KEYS[i + numeric.len()].into(), list.clone().into());
            }
        }
        if let Some(thinking) = &self.thinking {
            raw.insert("thinking".into(), super::thinking_value(thinking));
        }
        ModelInfo {
            id: self.id.clone(),
            kind: self.kind.clone(),
            thinking: self.thinking.clone(),
            raw,
        }
    }
}
