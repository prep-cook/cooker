//! OpenAI Responses request -> OpenAI Chat Completions request
//! (internal/translator/openai/openai/responses: openai_openai-responses_request.go,
//! openai_openai-responses_tools.go, responses_tool_index.go).

use std::collections::{HashMap, HashSet};

use crate::json::{self as gj, AnyValue, Kind, Res};

use crate::xlate::claude_responses::{extract_call_id, normalize_tool_call_outputs};
use crate::xlate::common::{UserTurnDrops, align_openai_tool_call_messages_with, go_lower, trim_space};
use crate::xlate::responses_tools::{tool_description, tool_parameters};

mod content;
mod tool_index;
use content::{
    SetOutput, UNAVAILABLE, combine_reasoning, effort_enables_reasoning, message_part, reasoning_content,
    response_format, set_custom_output, set_function_output, standalone_output, tool_choice, usable_reasoning,
};
use tool_index::tool_output_text;
pub(crate) use tool_index::{ToolIndex, unwrap_custom_tool_input};

struct Conversation<'i> {
    index: &'i ToolIndex,
    messages: Vec<Vec<u8>>,
    has_reasoning: bool,
    pending_calls: Vec<AnyValue>,
    pending_call_ids: Vec<Vec<u8>>,
    pending_reasoning: Vec<u8>,
    latest_reasoning: Vec<u8>,
    awaiting_outputs: HashSet<Vec<u8>>,
    output_counts: HashMap<Vec<u8>, usize>,
    duplicate_outputs: Vec<Vec<u8>>,
    mergeable_assistant: Option<usize>,
    drops: UserTurnDrops,
}

impl Conversation<'_> {
    fn fallback_reasoning(&self) -> Vec<u8> {
        if !self.latest_reasoning.is_empty() {
            return self.latest_reasoning.clone();
        }
        if self.has_reasoning {
            UNAVAILABLE.to_vec()
        } else {
            vec![]
        }
    }

    fn note_usable(&mut self, reasoning: &[u8]) {
        if usable_reasoning(reasoning) {
            self.latest_reasoning = reasoning.to_vec();
        }
    }

    fn flush_pending_calls(&mut self) {
        if self.pending_calls.is_empty() {
            return;
        }
        let reasoning = std::mem::take(&mut self.pending_reasoning);
        let calls = AnyValue::Array(std::mem::take(&mut self.pending_calls));
        let mut merged = false;
        if let Some(index) = self.mergeable_assistant
            && index + 1 == self.messages.len()
        {
            let assistant = gj::parse(&self.messages[index]).into_owned();
            if assistant.get("role").bytes().as_ref() == b"assistant" && !assistant.get("tool_calls").exists() {
                let mut updated = self.messages[index].clone();
                calls.set(&mut updated, "tool_calls");
                let combined = combine_reasoning(&assistant.get("reasoning_content").bytes(), &reasoning);
                if !combined.is_empty() {
                    gj::set_str(&mut updated, "reasoning_content", &combined);
                    self.note_usable(&combined);
                } else {
                    let fallback = self.fallback_reasoning();
                    if !fallback.is_empty() {
                        gj::set_str(&mut updated, "reasoning_content", &fallback);
                    }
                }
                self.messages[index] = updated;
                merged = true;
            }
        }
        if !merged {
            let mut message = br#"{"role":"assistant","tool_calls":[]}"#.to_vec();
            calls.set(&mut message, "tool_calls");
            if !reasoning.is_empty() {
                gj::set_str(&mut message, "reasoning_content", &reasoning);
                self.note_usable(&reasoning);
            } else {
                let fallback = self.fallback_reasoning();
                if !fallback.is_empty() {
                    gj::set_str(&mut message, "reasoning_content", &fallback);
                }
            }
            self.messages.push(message);
        }
        for id in std::mem::take(&mut self.pending_call_ids) {
            let id = trim_space(&id).to_vec();
            if !id.is_empty() {
                self.awaiting_outputs.insert(id);
            }
        }
        self.mergeable_assistant = None;
    }

    fn append_pending_reasoning(&mut self) {
        let reasoning = std::mem::take(&mut self.pending_reasoning);
        if reasoning.is_empty() {
            return;
        }
        self.note_usable(&reasoning);
        let mut message = br#"{"role":"assistant","content":"","reasoning_content":""}"#.to_vec();
        gj::set_str(&mut message, "reasoning_content", &reasoning);
        self.messages.push(message);
    }

    fn message(&mut self, item: &Res<'_>) {
        let mut role = item.get("role").bytes().into_owned();
        // Only a real user turn can be refused; developer text is sent as user text but
        // never counts as the user's own turn.
        let user_turn = role == b"user";
        if role == b"developer" {
            role = b"user".to_vec();
        }
        self.mergeable_assistant = None;
        if role != b"assistant" {
            self.append_pending_reasoning();
            self.latest_reasoning.clear();
        }
        let mut message = br#"{"role":"","content":[]}"#.to_vec();
        gj::set_str(&mut message, "role", &role);
        let content = item.get("content");
        if content.is_array() {
            let mut parts = vec![];
            // Counts the parts this turn really sends; an empty text part does not.
            let mut sendable = 0;
            content.each(|_, part| {
                let kind = part.get("type").bytes();
                match message_part(&part) {
                    Some(converted) => {
                        if !matches!(kind.as_ref(), b"" | b"input_text" | b"output_text")
                            || !part.get("text").bytes().is_empty()
                        {
                            sendable += 1;
                        }
                        parts.push(converted);
                    }
                    // Chat Completions takes a file id or inline bytes only.
                    None if user_turn && matches!(kind.as_ref(), b"input_file" | b"input_audio") => {
                        self.drops.drop_part(&String::from_utf8_lossy(&kind));
                    }
                    None => {}
                }
                true
            });
            if user_turn {
                self.drops.end_turn(sendable);
            }
            gj::set_items(&mut message, "content", &parts);
        } else if content.kind == Kind::String {
            gj::set_str(&mut message, "content", &content.s);
        }
        if role == b"assistant" {
            let pending = std::mem::take(&mut self.pending_reasoning);
            let reasoning = combine_reasoning(&pending, &item.get("reasoning_content").bytes());
            if !reasoning.is_empty() {
                gj::set_str(&mut message, "reasoning_content", &reasoning);
                self.note_usable(&reasoning);
            }
        }
        self.messages.push(message);
        if role == b"assistant" {
            self.mergeable_assistant = Some(self.messages.len() - 1);
        }
    }

    fn tool_call(&mut self, item: &Res<'_>, custom: bool) {
        let rc = item.get("reasoning_content").bytes().into_owned();
        self.pending_reasoning = combine_reasoning(&self.pending_reasoning, &rc);
        self.note_usable(&rc);
        let mut call = br#"{"id":"","type":"function","function":{"name":"","arguments":""}}"#.to_vec();
        let call_id = extract_call_id(item);
        if custom {
            gj::set_str(&mut call, "id", &call_id);
            let name = item.get("name").bytes().into_owned();
            let namespace = item.get("namespace").bytes();
            let name = if namespace.is_empty() {
                self.index.canonical_name(&name)
            } else {
                self.index.namespace_name(&namespace, &name)
            };
            gj::set_str(&mut call, "function.name", &name);
            let mut wrapped = br#"{"input":""}"#.to_vec();
            gj::set_str(&mut wrapped, "input", item.get("input").bytes());
            gj::set_str(&mut call, "function.arguments", &wrapped);
        } else {
            if !call_id.is_empty() {
                gj::set_str(&mut call, "id", &call_id);
            }
            let name = item.get("name");
            if name.exists() {
                let name = name.bytes().into_owned();
                let namespace = trim_space(&item.get("namespace").bytes()).to_vec();
                let name = if namespace.is_empty() {
                    self.index.canonical_name(&name)
                } else {
                    self.index.namespace_name(&namespace, &name)
                };
                gj::set_str(&mut call, "function.name", &name);
            }
            let arguments = item.get("arguments");
            if arguments.exists() {
                gj::set_str(&mut call, "function.arguments", arguments.bytes());
            }
        }
        self.pending_calls.push(AnyValue::from_res(&gj::parse(&call)));
        if !call_id.is_empty() {
            self.pending_call_ids.push(call_id);
        }
    }

    fn tool_output(&mut self, item: &Res<'_>, set: SetOutput) {
        self.mergeable_assistant = None;
        let call_id = extract_call_id(item);
        if !call_id.is_empty() {
            let count = self.output_counts.entry(call_id.clone()).or_default();
            *count += 1;
            if *count > 1 && !self.duplicate_outputs.contains(&call_id) {
                self.duplicate_outputs.push(call_id.clone());
            }
        }
        let output = item.get("output");
        if !self.awaiting_outputs.remove(&call_id) {
            if let Some(message) = standalone_output(&output, set) {
                self.messages.push(message);
            }
            return;
        }
        let mut message = br#"{"role":"tool","tool_call_id":"","content":""}"#.to_vec();
        gj::set_str(&mut message, "tool_call_id", &call_id);
        if output.exists() {
            set(&mut message, &output);
        }
        self.messages.push(message);
    }

    /// Replays the `input` items in order, then closes what is still pending.
    fn replay(&mut self, items: &[Res<'_>]) {
        for item in items {
            let mut kind = item.get("type").bytes().into_owned();
            if kind.is_empty() && !item.get("role").bytes().is_empty() {
                kind = b"message".to_vec();
            }
            if kind != b"function_call" && kind != b"custom_tool_call" {
                self.flush_pending_calls();
            }
            match kind.as_slice() {
                b"message" | b"" => self.message(item),
                b"reasoning" => {
                    let content = reasoning_content(item);
                    self.pending_reasoning = combine_reasoning(&self.pending_reasoning, &content);
                    self.note_usable(&content);
                }
                b"function_call" => self.tool_call(item, false),
                b"custom_tool_call" => self.tool_call(item, true),
                b"function_call_output" => self.tool_output(item, set_function_output),
                b"custom_tool_call_output" => self.tool_output(item, set_custom_output),
                _ => self.mergeable_assistant = None,
            }
        }
        self.flush_pending_calls();
        self.append_pending_reasoning();
    }
}

/// ConvertOpenAIResponsesRequestToOpenAIChatCompletions.
pub(crate) fn convert(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, crate::xlate::Error> {
    let (out, refused) = convert_with_refusal(model, raw, stream);
    refused.map(|()| out)
}

/// convertOpenAIResponsesRequestToOpenAIChatCompletions: the body, and separately the
/// refusal of a user turn left empty. Go's Chat Completions handler ignores the refusal
/// and sends the body (`ConvertOpenAIResponsesRequestToOpenAIChatCompletions`).
pub(crate) fn convert_with_refusal(
    model: &str,
    raw: &[u8],
    stream: bool,
) -> (Vec<u8>, Result<(), crate::xlate::Error>) {
    let mut out = br#"{"model":"","messages":[],"stream":false}"#.to_vec();
    let root = gj::parse(raw);
    let index = ToolIndex::new(&root);
    gj::set_str(&mut out, "model", model);
    gj::set_bool(&mut out, "stream", stream);
    set_output_options(&mut out, &root);
    let mut conversation = Conversation {
        index: &index,
        messages: vec![],
        has_reasoning: false,
        pending_calls: vec![],
        pending_call_ids: vec![],
        pending_reasoning: vec![],
        latest_reasoning: vec![],
        awaiting_outputs: HashSet::new(),
        output_counts: HashMap::new(),
        duplicate_outputs: vec![],
        mergeable_assistant: None,
        drops: UserTurnDrops::default(),
    };
    let instructions = root.get("instructions");
    if instructions.exists() {
        let mut system = br#"{"role":"system","content":""}"#.to_vec();
        gj::set_str(&mut system, "content", instructions.bytes());
        conversation.messages.push(system);
    }

    let input = root.get("input");
    if input.is_array() {
        let raw_items = input.array();
        let items = normalized_items(&raw_items);
        conversation.has_reasoning = has_reasoning(&root, &raw_items);
        conversation.replay(&items);
    } else if input.kind == Kind::String {
        let mut message = b"{}".to_vec();
        gj::set_str(&mut message, "role", "user");
        gj::set_str(&mut message, "content", &input.s);
        conversation.messages.push(message);
    }

    if !conversation.messages.is_empty() {
        let messages = align_openai_tool_call_messages_with(
            std::mem::take(&mut conversation.messages),
            &conversation.duplicate_outputs,
        );
        gj::set_raw(&mut out, "messages", gj::join(&messages));
    }

    set_tools(&mut out, &root, &index);
    let effort = root.get("reasoning.effort");
    if effort.exists() {
        let effort = go_lower(trim_space(&effort.bytes()));
        if !effort.is_empty() {
            gj::set_str(&mut out, "reasoning_effort", &effort);
        }
    }
    (out, conversation.drops.result())
}

/// `response_format` and `max_tokens`.
fn set_output_options(out: &mut Vec<u8>, root: &Res<'_>) {
    let format = root.get("text.format");
    if format.exists()
        && let Some(format) = response_format(&format)
    {
        gj::set_raw(out, "response_format", format);
    }
    let max_tokens = root.get("max_output_tokens");
    if max_tokens.exists() {
        gj::set_raw(out, "max_tokens", &max_tokens.raw);
    }
}

/// The `input` items with their tool outputs normalized. Where the id-less outputs cannot
/// be matched to one call each, they stay without an id.
fn normalized_items<'a>(raw_items: &[Res<'a>]) -> Vec<Res<'a>> {
    let is_output = |i: &Res<'_>| {
        matches!(
            i.get("type").bytes().as_ref(),
            b"function_call_output" | b"custom_tool_call_output"
        )
    };
    let is_call = |i: &Res<'_>| matches!(i.get("type").bytes().as_ref(), b"function_call" | b"custom_tool_call");
    let mut explicit: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut missing_ids = 0;
    for item in raw_items.iter().filter(|i| is_output(i)) {
        let id = extract_call_id(item);
        if id.is_empty() {
            missing_ids += 1;
        } else {
            *explicit.entry(id).or_default() += 1;
        }
    }
    let unclaimed: HashSet<Vec<u8>> = raw_items
        .iter()
        .filter(|i| is_call(i))
        .map(extract_call_id)
        .filter(|id| !id.is_empty() && !explicit.contains_key(id))
        .collect();
    let mut items = normalize_tool_call_outputs(raw_items.to_vec());
    if missing_ids > 1 || (missing_ids > 0 && unclaimed.len() > 1) {
        for (i, item) in items.iter_mut().enumerate() {
            if is_output(item) && i < raw_items.len() && extract_call_id(&raw_items[i]).is_empty() {
                let mut raw = item.raw.to_vec();
                for key in ["call_id", "tool_call_id", "callId"] {
                    gj::delete(&mut raw, key);
                }
                *item = gj::parse(&raw).into_owned();
            }
        }
    }
    items
}

/// Whether the request enables reasoning, or its history carries any.
fn has_reasoning(root: &Res<'_>, raw_items: &[Res<'_>]) -> bool {
    let effort = root.get("reasoning.effort");
    let flat_effort = root.get("reasoning_effort");
    let reasoning = root.get("reasoning");
    let declared = if effort.exists() {
        effort_enables_reasoning(&effort)
    } else if flat_effort.exists() {
        effort_enables_reasoning(&flat_effort)
    } else if reasoning.exists() {
        let raw = go_lower(trim_space(&reasoning.bytes()));
        !matches!(raw.as_slice(), b"" | b"none" | b"false" | b"{}")
    } else {
        false
    };
    declared
        || raw_items
            .iter()
            .any(|i| i.get("type").bytes().as_ref() == b"reasoning" || i.get("reasoning_content").exists())
}

fn set_tools(out: &mut Vec<u8>, root: &Res<'_>, index: &ToolIndex) {
    let tools: Vec<AnyValue> = index
        .chat_tools()
        .iter()
        .map(|t| AnyValue::from_res(&gj::parse(t)))
        .collect();
    if !tools.is_empty() {
        AnyValue::Array(tools).set(out, "tools");
        let parallel = root.get("parallel_tool_calls");
        if parallel.exists() {
            gj::set_bool(out, "parallel_tool_calls", parallel.bool());
        }
        let choice = root.get("tool_choice");
        if choice.exists() {
            gj::set_raw(out, "tool_choice", tool_choice(&choice, index));
        }
    }
}
