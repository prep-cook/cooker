//! Turns for an Anthropic-compatible address that serves other models. Anthropic joins
//! messages of one role itself; such an address may not.

use super::Ctx;
use crate::openai_compat::is_deepseek;
use crate::rawjson::{self, Kind};
use crate::signature::{Provider, provider_from_model_name};

/// DeepSeek takes a tool turn only with its thinking, which may be empty.
const EMPTY_THINKING: &str = r#"{"type":"thinking","thinking":"","signature":""}"#;

struct Turn {
    role: String,
    /// Each block's type and its JSON.
    blocks: Vec<(String, String)>,
}

impl Ctx<'_> {
    pub(super) fn join_turns(&self, body: String) -> String {
        if self.first_party || provider_from_model_name(&self.upstream_model) == Provider::Claude {
            return body;
        }
        join(body, is_deepseek(&self.base_url, &self.upstream_model))
    }
}

fn join(body: String, deepseek: bool) -> String {
    let messages = rawjson::get(&body, "messages").items();
    let split = |pair: &[rawjson::Value<'_>]| pair[0].get("role").str() == pair[1].get("role").str();
    if !deepseek && !messages.windows(2).any(split) {
        return body;
    }
    let mut turns: Vec<Turn> = Vec::new();
    for message in &messages {
        let content = message.get("content");
        let mut blocks: Vec<_> = if content.kind() == Kind::String {
            let text = format!(r#"{{"type":"text","text":{}}}"#, content.json());
            vec![("text".to_owned(), text)]
        } else {
            let block = |part: &rawjson::Value<'_>| (part.get("type").str().to_owned(), part.json().to_owned());
            content.items().iter().map(block).collect()
        };
        // DeepSeek refuses the type, and only its maker can read it.
        blocks.retain(|(kind, _)| !deepseek || kind != "redacted_thinking");
        let role = message.get("role").str().to_owned();
        match turns.last_mut() {
            _ if blocks.is_empty() => {}
            Some(turn) if turn.role == role => turn.blocks.append(&mut blocks),
            _ => turns.push(Turn { role, blocks }),
        }
    }
    let thinks = deepseek && rawjson::get(&body, "thinking.type").str() != "disabled";
    let turns: Vec<_> = turns.into_iter().map(|turn| turn.write(thinks)).collect();
    rawjson::set_raw(&body, "messages", &format!("[{}]", turns.join(",")))
}

impl Turn {
    fn write(mut self, thinks: bool) -> String {
        // The results of a turn's calls stand before what the user adds.
        self.blocks.sort_by_key(|(kind, _)| kind != "tool_result");
        let has = |kind: &str| self.blocks.iter().any(|(k, _)| k == kind);
        if thinks && has("tool_use") && !has("thinking") {
            self.blocks.insert(0, (String::new(), EMPTY_THINKING.to_owned()));
        }
        let blocks: Vec<_> = self.blocks.into_iter().map(|(_, json)| json).collect();
        format!(r#"{{"role":"{}","content":[{}]}}"#, self.role, blocks.join(","))
    }
}
