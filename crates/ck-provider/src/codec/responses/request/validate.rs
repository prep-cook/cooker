use super::super::{is, string};
use super::write::results::outcome;
use super::{ANTIGRAVITY, foreign, reasoning};
use crate::codec::chat::request::gemini::{json_mode, plain_text};
use crate::codec::chat::request::json_schema;
use crate::codec::chat::request_schema::only;
use crate::codec::{
    Error, Operation, RequestView, Result,
    document::{Document, Value},
    table::Table,
};
use std::collections::hash_map::RandomState;

/// Tool call IDs by hash, then message ordinal, then ID node: one sorted index replaces a
/// history rescan for every tool output.
type CallIndex = Table<(u64, u64, usize)>;
/// The call index, the ordinal of the message being validated, and whether another
/// protocol's opaque part may pass.
#[derive(Clone, Copy)]
struct Calls<'a> {
    foreign_opaque: bool,
    index: &'a CallIndex,
    hasher: &'a RandomState,
    ordinal: u64,
}

/// Codex counts a projection of its generation request.
pub fn validate(mut view: RequestView<'_>, destination: &str) -> Result<()> {
    if view.operation == Operation::CountTokens {
        match destination {
            "codex" => view.operation = Operation::Generate,
            ANTIGRAVITY => {}
            _ => return Err(Error::Unsupported),
        }
    }
    check(view, destination, false)
}
pub fn check(view: RequestView<'_>, destination: &str, foreign_opaque: bool) -> Result<()> {
    let doc = view.document;
    let root = doc.root();
    if let Some(model) = doc.member(root, "model")? {
        string(doc, model)?;
    } else {
        let prompt = super::native::native(doc, root, "prompt")?.ok_or(Error::Schema)?;
        string(doc, doc.required(prompt, "id")?)?;
        if !matches!(destination, "responses" | "codex") {
            return Err(Error::Unsupported);
        }
    }
    if view.operation != Operation::Generate
        && doc
            .member(root, "stream")?
            .is_some_and(|n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Bool(true))))
    {
        return Err(Error::Unsupported);
    }
    if foreign::request(doc)? {
        answer_controls(doc, root)?;
        foreign::check_choice(doc)?;
    }
    if let Some(choice) = doc.member(root, "tool_choice")?
        && matches!(doc.node(choice)?.value, Value::Object)
        && let Some(allowed) = doc.member(choice, "allowed_tools")?
    {
        nested_allowed(doc, choice, allowed)?;
    }
    if json_schema::from_gemini(doc)? {
        gemini_controls(doc)?;
    }
    let messages = doc.required(root, "messages")?;
    if !matches!(doc.node(messages)?.value, Value::Array) {
        return Err(Error::Schema);
    }
    let x = doc.member(root, "x_ck")?;
    let continued = match x {
        Some(x) => continued(doc, x)?,
        None => false,
    };
    doc.with_table(|index| {
        let hasher = RandomState::new();
        index_calls(doc, messages, index, &hasher)?;
        for (ordinal, message) in doc.children(messages)?.enumerate() {
            let calls = Calls {
                foreign_opaque,
                index,
                hasher: &hasher,
                ordinal: ordinal as u64,
            };
            validate_message(view, message, calls, continued)?;
        }
        Ok(())
    })?;
    if let Some(x) = x {
        validate_extensions(doc, x, destination == "codex")?;
    }
    Ok(())
}

/// Refuses a request for an answer Responses cannot give: several choices, audio or log
/// probabilities.
fn answer_controls(doc: &Document, root: usize) -> Result<()> {
    if let Some(n) = doc.member(root, "n")?
        && !matches!(doc.node(n)?.value, Value::Null)
        && doc.unsigned(n)? != 1
    {
        return Err(Error::Unsupported);
    }
    if let Some(modalities) = doc.member(root, "modalities")?
        && matches!(doc.node(modalities)?.value, Value::Array)
    {
        for modality in doc.children(modalities)? {
            if !doc.string_is(modality, "text")? {
                return Err(Error::Unsupported);
            }
        }
    }
    // Chat `logprobs` would map to `include: ["message.output_text.logprobs"]`, but nothing
    // translates the returned log probabilities back, so a request for them is refused rather
    // than dropped. `false` and null ask for the default, which egress leaves unwritten.
    if let Some(n) = doc.member(root, "logprobs")?
        && !matches!(doc.node(n)?.value, Value::Null | Value::Bool(false))
    {
        return Err(Error::Unsupported);
    }
    if let Some(config) = foreign::gemini_config(doc)? {
        for name in ["responseLogprobs", "response_logprobs"] {
            if let Some(n) = doc.member(config, name)?
                && !matches!(doc.node(n)?.value, Value::Null | Value::Bool(false))
            {
                return Err(Error::Unsupported);
            }
        }
    }
    Ok(())
}

/// Gemini JSON mode and function declarations, which egress writes in JSON Schema.
fn gemini_controls(doc: &Document) -> Result<()> {
    let root = doc.root();
    if let Some(format) = doc.member(root, "response_format")?
        && !plain_text(doc, format)?
    {
        json_mode(doc, format)?;
    }
    if let Some(tools) = doc.member(root, "tools")? {
        for tool in doc.children(tools)? {
            json_schema::check_function(doc, doc.required(tool, "function")?, true)?;
        }
    }
    Ok(())
}
/// A nested allowed-tools choice, which egress writes flat. Responses lists a function or custom
/// tool by `type` and `name` alone, so any other member is unsupported.
fn nested_allowed(doc: &Document, choice: usize, allowed: usize) -> Result<()> {
    only(doc, choice, &["type", "allowed_tools"])?;
    only(doc, allowed, &["mode", "tools"])?;
    for tool in doc.children(doc.required(allowed, "tools")?)? {
        let mut carrier = Err(Error::Unsupported);
        for kind in ["function", "custom"] {
            if is(doc, tool, "type", kind)? {
                carrier = Ok(kind);
            }
        }
        let carrier = carrier?;
        only(doc, tool, &["type", carrier])?;
        only(doc, doc.required(tool, carrier)?, &["name"])?;
    }
    Ok(())
}
/// Whether the request continues stored state (`previous_response_id` or `conversation`), whose
/// calls the upstream links tool outputs to. Only a string identity, or a conversation object with
/// a string `id`, names such state; null or a malformed value does not.
fn continued(doc: &Document, x: usize) -> Result<bool> {
    if let Some(session) = doc.member(x, "session")?
        && let Some(id) = doc.member(session, "previous_response_id")?
        && string(doc, id).is_ok()
    {
        return Ok(true);
    }
    let Some(conversation) = doc
        .member(x, "provider_parameters")?
        .map(|providers| doc.member(providers, "responses"))
        .transpose()?
        .flatten()
        .map(|responses| doc.member(responses, "conversation"))
        .transpose()?
        .flatten()
    else {
        return Ok(false);
    };
    let id = match doc.node(conversation)?.value {
        Value::Object => doc.member(conversation, "id")?,
        _ => Some(conversation),
    };
    Ok(id.is_some_and(|id| string(doc, id).is_ok()))
}
/// Indexes every call ID. A repeated ID is accepted: the Responses API documents no uniqueness
/// rule for `call_id`, and an output then links to any earlier call with it.
fn index_calls(doc: &Document, messages: usize, index: &mut CallIndex, hasher: &RandomState) -> Result<()> {
    for (ordinal, message) in doc.children(messages)?.enumerate() {
        if let Some(list) = doc.member(message, "tool_calls")? {
            for call in doc.children(list)? {
                let id = doc.required(call, "id")?;
                string(doc, id)?;
                index.push((string_hash(doc, id, hasher)?, ordinal as u64, id))?;
            }
        }
    }
    index.sort_unstable();
    Ok(())
}
/// Whether a call in a message before `calls.ordinal`, or with `own` in that message, has the
/// ID `id`.
fn prior_call(doc: &Document, calls: Calls<'_>, id: usize, own: bool) -> Result<bool> {
    let hash = string_hash(doc, id, calls.hasher)?;
    let first = calls.index.partition_point(|entry| entry.0 < hash);
    for &(_, _, call) in calls.index[first..]
        .iter()
        .take_while(|entry| entry.0 == hash && (entry.1 < calls.ordinal || (own && entry.1 == calls.ordinal)))
    {
        if doc.equal_strings(call, id)? {
            return Ok(true);
        }
    }
    Ok(false)
}
fn string_hash(doc: &Document, node: usize, hasher: &RandomState) -> Result<u64> {
    use std::hash::{BuildHasher, Hasher};
    let mut state = hasher.build_hasher();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        state.write_u32(c as u32);
    }
    Ok(state.finish())
}
/// Validates one message; a tool output must follow its call unless `continued` stored state
/// may own the call.
fn validate_message(view: RequestView<'_>, message: usize, calls: Calls<'_>, continued: bool) -> Result<()> {
    let doc = view.document;
    let role = doc.required(message, "role")?;
    let mut valid = false;
    for value in ["system", "developer", "user", "assistant", "tool"] {
        valid |= doc.string_is(role, value)?;
    }
    if !valid {
        return Err(Error::Unsupported);
    }
    if is(doc, message, "role", "tool")? {
        let id = doc.required(message, "tool_call_id")?;
        string(doc, id)?;
        if !continued && !prior_call(doc, calls, id, false)? {
            return Err(Error::Schema);
        }
    }
    if let Some(calls) = doc.member(message, "tool_calls")? {
        for call in doc.children(calls)? {
            string(doc, doc.required(call, "id")?)?;
            let function = doc.required(call, "function")?;
            string(doc, doc.required(function, "name")?)?;
        }
    }
    // An Anthropic server tool answers in the assistant message that calls it.
    let own = is(doc, message, "role", "assistant")?;
    if let Some(content) = doc.member(message, "content")? {
        match doc.node(content)?.value {
            Value::Null | Value::String(_) | Value::Text(_) | Value::Fragments | Value::Utf8Media => (),
            Value::Array => {
                for part in doc.children(content)? {
                    if is(doc, part, "type", "tool_result")? {
                        tool_result(view, part, calls, (continued, own))?;
                    } else {
                        validate_part(view, part, calls.foreign_opaque)?;
                    }
                }
            }
            _ => return Err(Error::Schema),
        }
    }
    Ok(())
}
/// A tool result part, which egress writes as a `function_call_output` item: its content, or a
/// Gemini response as text. Another protocol's block in the content is its JSON text.
fn tool_result(view: RequestView<'_>, part: usize, calls: Calls<'_>, (continued, own): (bool, bool)) -> Result<()> {
    let doc = view.document;
    let id = doc.required(part, "tool_call_id")?;
    string(doc, id)?;
    if !continued && !prior_call(doc, calls, id, own)? {
        return Err(Error::Schema);
    }
    if let Some(error) = doc.member(part, "is_error")?
        && !matches!(doc.node(error)?.value, Value::Bool(_) | Value::Null)
    {
        return Err(Error::Schema);
    }
    if outcome(doc, part)?.is_some() {
        return Ok(());
    }
    if let Some(content) = doc.member(part, "content")? {
        if !matches!(doc.node(content)?.value, Value::Array) {
            return Err(Error::Schema);
        }
        for item in doc.children(content)? {
            validate_part(view, item, true)?;
        }
    }
    Ok(())
}
fn validate_part(view: RequestView<'_>, part: usize, foreign_opaque: bool) -> Result<()> {
    let doc = view.document;
    let kind = doc.required(part, "type")?;
    let mut supported = false;
    for k in [
        "text",
        "reasoning",
        "reasoning_summary",
        "refusal",
        "encrypted",
        "redacted",
        "image",
        "audio",
        "document",
        "opaque",
    ] {
        supported |= doc.string_is(kind, k)?;
    }
    // Text-like kinds carry their text in `text`; egress writes it as the native member.
    for k in ["text", "reasoning", "reasoning_summary", "refusal"] {
        if doc.string_is(kind, k)? {
            string(doc, doc.required(part, "text")?)?;
        }
    }
    if doc.string_is(kind, "audio")? {
        let source = doc.required(part, "source")?;
        let mime = doc.required(part, "mime")?;
        if !is(doc, source, "kind", "data")?
            || (!doc.string_is(mime, "audio/mpeg")? && !doc.string_is(mime, "audio/wav")?)
        {
            return Err(Error::Unsupported);
        }
        view.media
            .get(doc, doc.required(source, "ref")?)?
            .ok_or(Error::Position)?;
    }
    // Another protocol's opaque block, such as an Anthropic compaction, never goes to Responses
    // (owner ruling).
    if !supported || (!foreign_opaque && doc.string_is(kind, "opaque")? && !is(doc, part, "protocol", "responses")?) {
        return Err(Error::Unsupported);
    }
    Ok(())
}
/// Refuses gateway extensions that name content a Responses upstream cannot read. Another
/// protocol's parameters, such as Anthropic `top_k`, and its signatures are left out.
fn validate_extensions(doc: &Document, x: usize, codex: bool) -> Result<()> {
    if let Some(providers) = doc.member(x, "provider_parameters")? {
        if codex && let Some(group) = doc.member(providers, "codex")? {
            only(doc, group, &["stream_options"])?;
            if let Some(stream) = doc.member(group, "stream_options")? {
                only(doc, stream, &["reasoning_summary_delivery"])?;
            }
        }
        // The cache holds a part of the conversation.
        if let Some(gemini) = doc.member(providers, "gemini")?
            && doc.member(gemini, "cachedContent")?.is_some()
        {
            return Err(Error::Unsupported);
        }
    }
    if let Some(thinking) = doc.member(x, "thinking")?
        && !is(doc, x, "original_protocol", "responses")?
    {
        foreign_thinking(doc, thinking, codex)?;
    }
    if let Some(session) = doc.member(x, "session")? {
        for field in doc.children(session)? {
            if !doc.name_is(doc.node(field)?.name.ok_or(Error::Schema)?, "previous_response_id")? {
                return Err(Error::Unsupported);
            }
        }
    }
    Ok(())
}
/// Refuses another protocol's malformed thinking before egress translates it: a string `include`
/// is the summary, Gemini's `includeThoughts: true` asks for `auto`, and a budget is a number.
fn foreign_thinking(doc: &Document, thinking: usize, codex: bool) -> Result<()> {
    if let Some(include) = doc.member(thinking, "include")?
        && !matches!(
            doc.node(include)?.value,
            Value::Bool(_) | Value::Null | Value::String(_) | Value::Text(_)
        )
    {
        return Err(Error::Unsupported);
    }
    reasoning::budget_effort(doc, thinking, codex).map(|_| ())
}
