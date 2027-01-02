use super::request_foreign::{
    SystemRun, control, following, gemini_source, has_calls, omitted, omitted_part, signed_reasoning,
};
use crate::codec::{
    Error, Operation, RequestView, Result,
    chat::request::strings::{RepeatedNames, Strings},
    client_tools::from_responses,
    document::{Document, Value},
};

const MEDIA: [&str; 4] = ["image", "audio", "video", "document"];

pub fn validate(view: RequestView<'_>) -> Result<()> {
    if view.operation == Operation::Compact {
        return Err(Error::Unsupported);
    }
    let doc = view.document;
    let root = doc.root();
    super::string(doc, doc.required(root, "model")?)?;
    messages(view)?;
    controls(doc)?;
    if let Some(x) = doc.member(root, "x_ck")? {
        extension(doc, x)?;
    }
    view.media.validate_registrations(doc, 0)?;
    Ok(())
}
/// Roles, content parts and history tool calls.
fn messages(view: RequestView<'_>) -> Result<()> {
    let doc = view.document;
    let root = doc.root();
    let messages = doc.required(root, "messages")?;
    super::array(doc, messages)?;
    doc.with_table(|table| {
        let mut calls = Strings::new(table);
        index_calls(doc, messages, &mut calls)?;
        turns(view, messages, &calls)
    })
}
/// Checks each message against the model turn before it.
fn turns(view: RequestView<'_>, messages: usize, index: &Strings<'_>) -> Result<()> {
    let doc = view.document;
    let (mut turn, mut last) = (None::<Turn>, None);
    let mut system_run = SystemRun::default();
    let mut names = RepeatedNames::default();
    for message in doc.children(messages)? {
        if omitted(doc, message)? {
            continue;
        }
        let answers = Answers {
            calls: index,
            run: turn.map(|turn| turn.start),
        };
        // A system message between calls and their results ends no turn.
        if system_run.deferred(doc, message)? {
            content(view, message, answers, &mut names)?;
            continue;
        }
        let previous = last.replace(message);
        let role = doc.required(message, "role")?;
        if doc.string_is(role, "tool")? {
            tool_message(view, message, answers, &mut names)?;
            continue;
        }
        if !system(doc, message)? && !doc.string_is(role, "user")? && !doc.string_is(role, "assistant")? {
            return Err(Error::Unsupported);
        }
        content(view, message, answers, &mut names)?;
        if let Some(calls) = doc.member(message, "tool_calls")? {
            super::array(doc, calls)?;
            for call in doc.children(calls)? {
                if !super::request_search::call(doc, call)? {
                    history_call(doc, call)?;
                }
            }
        }
        let joins = match (previous, turn) {
            (Some(p), Some(turn)) => !super::is(doc, p, "role", "tool")? && turn.continues(doc, message)?,
            _ => false,
        };
        if !joins {
            turn = Some(Turn::new(doc, message)?);
        }
    }
    Ok(())
}
/// A function call with object arguments, or a Responses client's custom tool call, whose input
/// is text.
fn history_call(doc: &Document, call: usize) -> Result<()> {
    let responses = from_responses(doc)?;
    let custom = responses && super::is(doc, call, "type", "custom")?;
    if !custom && !super::is(doc, call, "type", "function")? {
        return Err(Error::Unsupported);
    }
    let invalid = !custom && super::is(doc, call, "arguments_format", "invalid_json")?;
    if let Some(format) = doc.member(call, "arguments_format")?
        && !invalid
        && !doc.string_is(format, if custom { "text" } else { "json" })?
    {
        return Err(Error::Unsupported);
    }
    super::string(doc, doc.required(call, "id")?)?;
    let function = doc.required(call, "function")?;
    super::string(doc, doc.required(function, "name")?)?;
    if responses && let Some(namespace) = doc.member(function, "namespace")? {
        super::string(doc, namespace)?;
    }
    match doc.member(function, "arguments")? {
        Some(args) if !custom && !invalid => super::object(doc, args),
        _ => Ok(()),
    }
}
/// A message's content other than a tool message's; `answers` holds the model turn before it.
fn content(view: RequestView<'_>, message: usize, answers: Answers<'_>, names: &mut RepeatedNames) -> Result<()> {
    let doc = view.document;
    let Some(content) = doc.member(message, "content")? else {
        return Ok(());
    };
    match doc.node(content)?.value {
        Value::String(_) | Value::Text(_) | Value::Fragments | Value::Utf8Media => Ok(()),
        // Egress orders a message's results by their calls, which keeps the place of
        // its other parts only while the results stand together.
        Value::Array => {
            let (mut blocks, mut inside) = (0, false);
            let signed = signed_reasoning(doc, message)?;
            for part in doc.children(content)? {
                if !omitted_part(doc, part, signed)? {
                    validate_part(view, part, answers, names)?;
                }
                let result = is_result(doc, part)?;
                blocks += usize::from(result && !inside);
                inside = result;
            }
            if blocks > 1 {
                return Err(Error::Unsupported);
            }
            Ok(())
        }
        // OpenAI sends a tool-call message's empty content as null.
        Value::Null
            if super::is(doc, message, "role", "assistant")?
                && doc
                    .member(message, "tool_calls")?
                    .map(|calls| doc.children(calls).map(|mut c| c.next().is_some()))
                    .transpose()?
                    .unwrap_or(false) =>
        {
            Ok(())
        }
        _ => Err(Error::Unsupported),
    }
}
/// A model turn by its first message. Whether later messages may join it depends on that message
/// alone, so it is found once rather than for every message of a long turn.
#[derive(Clone, Copy)]
pub(super) struct Turn {
    pub(super) start: usize,
    joinable: bool,
}
impl Turn {
    /// A Responses client sends each call and text of one answer as its own item, which ingress
    /// wraps in its own message; Gemini states them as one turn with the results right behind it.
    /// Such a turn starts with a call or signed reasoning, so it already has a part. Gemini's own
    /// turns stay as sent.
    pub(super) fn new(doc: &Document, start: usize) -> Result<Self> {
        let joinable = is_split(doc, start)? && (has_calls(doc, start)? || signed_reasoning(doc, start)?.is_some());
        Ok(Self { start, joinable })
    }
    /// Whether `message`, next to this turn, belongs to it.
    pub(super) fn continues(self, doc: &Document, message: usize) -> Result<bool> {
        Ok(self.joinable && is_split(doc, message)?)
    }
    /// The message of this turn after `message`.
    pub(super) fn after(self, doc: &Document, message: usize) -> Result<Option<usize>> {
        // Only a turn that takes more looks ahead: that passes the system messages behind it.
        if !self.joinable {
            return Ok(None);
        }
        Ok(match following(doc, message)? {
            Some(n) if self.continues(doc, n)? => Some(n),
            _ => None,
        })
    }
}
/// Whether `message` is an assistant message of another protocol, not a Gemini turn as sent.
fn is_split(doc: &Document, message: usize) -> Result<bool> {
    Ok(super::is(doc, message, "role", "assistant")? && super::origin(doc, message, "parts")?.is_none())
}
/// Indexes every call ID under the first message of its model turn: one pass over the history
/// replaces a rescan of the turn for each of its results.
pub(super) fn index_calls(doc: &Document, messages: usize, index: &mut Strings<'_>) -> Result<()> {
    let (mut turn, mut system_run) = (None::<Turn>, SystemRun::default());
    for message in doc.children(messages)? {
        if omitted(doc, message)? || system_run.deferred(doc, message)? {
            continue;
        }
        let own = match turn {
            Some(turn) if turn.continues(doc, message)? => turn,
            _ => Turn::new(doc, message)?,
        };
        turn = Some(own);
        if let Some(calls) = doc.member(message, "tool_calls")? {
            for call in doc.children(calls)? {
                if !super::request_search::call(doc, call)?
                    && let Some(id) = doc.member(call, "id")?
                {
                    index.push(doc, id, own.start, call)?;
                }
            }
        }
    }
    index.sort();
    Ok(())
}
/// The calls a result may answer: those of the model turn that starts at message `run`.
#[derive(Clone, Copy)]
pub(super) struct Answers<'a> {
    pub(super) calls: &'a Strings<'a>,
    pub(super) run: Option<usize>,
}
impl Answers<'_> {
    /// The one call with `id`, behind its place in the history; none when no call or several of
    /// the turn carry it.
    pub(super) fn call(self, doc: &Document, id: usize) -> Result<Option<(usize, usize)>> {
        let Some(turn) = self.run else {
            return Ok(None);
        };
        let mut found = self.calls.find(doc, id, turn, usize::MAX)?;
        let first = found.next().transpose()?;
        Ok(match found.next() {
            Some(second) => second.map(|_| None)?,
            None => first,
        })
    }
}
/// Whether `node` is a Chat tool message or a tool result part without Gemini's `result`: both
/// answer a call of the preceding model turn by id.
pub(super) fn is_result(doc: &Document, node: usize) -> Result<bool> {
    Ok(super::is(doc, node, "role", "tool")?
        || (super::is(doc, node, "type", "tool_result")? && doc.member(node, "result")?.is_none()))
}
/// A Chat tool message, or a tool result without Gemini's `result`, answers a call of the
/// preceding model turn. Its text and media are sent as they are, anything else as JSON text.
/// Egress writes the name of that call into it, which `names` counts.
fn tool_message(view: RequestView<'_>, message: usize, answers: Answers<'_>, names: &mut RepeatedNames) -> Result<()> {
    let doc = view.document;
    let id = doc.required(message, "tool_call_id")?;
    super::string(doc, id)?;
    let (_, call) = answers.call(doc, id)?.ok_or(Error::Unsupported)?;
    names.add(doc, doc.required(call, "function")?)?;
    if let Some(content) = doc.member(message, "content")?
        && matches!(doc.node(content)?.value, Value::Array)
    {
        for part in doc.children(content)? {
            if super::is(doc, part, "type", "text")? {
                super::string(doc, doc.required(part, "text")?)?;
            } else if is_media(doc, part)? {
                validate_part(view, part, answers, names)?;
            }
        }
    }
    Ok(())
}
pub(super) fn is_media(doc: &Document, part: usize) -> Result<bool> {
    for name in MEDIA {
        if super::is(doc, part, "type", name)? {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Sampling, limits, modalities and tools; Chat controls Gemini cannot express fail.
fn controls(doc: &Document) -> Result<()> {
    let root = doc.root();
    for key in ["temperature", "top_p"] {
        if let Some(n) = control(doc, key)?
            && !matches!(doc.node(n)?.value, Value::Number(_) | Value::Unsigned(_))
        {
            return Err(Error::Schema);
        }
    }
    for key in ["max_tokens", "max_completion_tokens", "n", "seed"] {
        if let Some(n) = control(doc, key)? {
            doc.unsigned(n)?;
        }
    }
    if let Some(modalities) = control(doc, "modalities")? {
        super::array(doc, modalities)?;
        for modality in doc.children(modalities)? {
            if !["text", "image", "audio", "video"]
                .iter()
                .try_fold(false, |yes, v| Ok::<_, Error>(yes || doc.string_is(modality, v)?))?
            {
                return Err(Error::Unsupported);
            }
        }
    }
    if control(doc, "audio")?.is_some() {
        return Err(Error::Unsupported);
    }
    if let Some(n) = doc.member(root, "logit_bias")?
        && !matches!(doc.node(n)?.value, Value::Null)
        && !(matches!(doc.node(n)?.value, Value::Object) && doc.node(n)?.first.is_none())
    {
        return Err(Error::Unsupported);
    }
    for key in ["presence_penalty", "frequency_penalty"] {
        if let Some(n) = doc.member(root, key)?
            && !matches!(doc.node(n)?.value, Value::Number(_) | Value::Unsigned(_) | Value::Null)
        {
            return Err(Error::Schema);
        }
    }
    // Chat and Responses log probabilities have no mapping to `responseLogprobs` and back,
    // so a request for them is refused rather than dropped. A Gemini client's own controls
    // stay in its native `generationConfig`.
    if let Some(n) = doc.member(root, "logprobs")?
        && !matches!(doc.node(n)?.value, Value::Null | Value::Bool(false))
    {
        return Err(Error::Unsupported);
    }
    if let Some(n) = doc.member(root, "top_logprobs")?
        && !matches!(doc.node(n)?.value, Value::Null)
    {
        return Err(Error::Unsupported);
    }
    // Hints Gemini has no control for: it may run calls in parallel and stores nothing.
    for key in ["parallel_tool_calls", "store"] {
        if let Some(n) = doc.member(root, key)?
            && !matches!(doc.node(n)?.value, Value::Null | Value::Bool(_))
        {
            return Err(Error::Unsupported);
        }
    }
    if let Some(format) = control(doc, "response_format")?
        && !["text", "json_object", "json_schema"]
            .iter()
            .try_fold(false, |yes, kind| {
                Ok::<_, Error>(yes || super::is(doc, format, "type", kind)?)
            })?
    {
        return Err(Error::Unsupported);
    }
    super::request_foreign::tools(doc)
}
/// Session, transport, provider parameters, replay and a Chat `reasoning` object.
fn extension(doc: &Document, x: usize) -> Result<()> {
    for key in ["session", "transport"] {
        if doc.member(x, key)?.is_some() {
            return Err(Error::Unsupported);
        }
    }
    if let Some(provider) = doc.member(x, "provider_parameters")? {
        for native in doc.children(provider)? {
            let name = doc.node(native)?.name.ok_or(Error::Schema)?;
            if doc.name_is(name, "anthropic")? {
                anthropic_parameters(doc, native)?;
            } else if doc.name_is(name, "responses")? {
                responses_parameters(doc, native)?;
            } else if !doc.name_is(name, "gemini")? && !doc.name_is(name, "codex")? && doc.node(native)?.first.is_some()
            {
                // Codex keeps only its summary delivery there, a hint.
                return Err(Error::Unsupported);
            }
        }
    }
    replay(doc, x)?;
    // A Chat `reasoning` object's token budget is Gemini's `thinkingBudget`.
    if super::is(doc, x, "original_protocol", "chat")?
        && let Some(thinking) = doc.member(x, "thinking")?
        && let Some(object) = doc.member(thinking, "native")?
        && let Some(budget) = doc.member(object, "max_tokens")?
        && !matches!(doc.node(budget)?.value, Value::Null)
    {
        doc.unsigned(budget)?;
    }
    Ok(())
}
/// Another provider's signatures and encrypted reasoning are left out; a compaction item holds
/// the conversation itself, so it is refused.
fn replay(doc: &Document, x: usize) -> Result<()> {
    let Some(replay) = doc.member(x, "replay")? else {
        return Ok(());
    };
    let gemini = gemini_source(doc)?;
    for entry in doc.children(replay)? {
        if super::is(doc, entry, "kind", "gemini")? {
            super::string(doc, doc.required(entry, "signature")?)?;
        } else if gemini
            || doc
                .member(entry, "compaction")?
                .map(|n| doc.node(n))
                .transpose()?
                .is_some_and(|n| matches!(n.value, Value::Bool(true)))
        {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}
/// Anthropic's `top_k` is Gemini's `topK`. Context edits, betas, containers and hosted MCP
/// servers are left out; its other parameters have no Gemini form.
fn anthropic_parameters(doc: &Document, native: usize) -> Result<()> {
    'fields: for f in doc.children(native)? {
        let name = doc.node(f)?.name.ok_or(Error::Schema)?;
        for hint in ["context_management", "betas", "container", "mcp_servers"] {
            if doc.name_is(name, hint)? {
                continue 'fields;
            }
        }
        if !doc.name_is(name, "top_k")? {
            return Err(Error::Unsupported);
        }
        if !matches!(doc.node(f)?.value, Value::Null) {
            doc.unsigned(f)?;
        }
    }
    Ok(())
}
/// `include`, `text.verbosity`, truncation and cache options are hints. A stored conversation,
/// a background response and a tool call limit are not.
fn responses_parameters(doc: &Document, native: usize) -> Result<()> {
    for f in doc.children(native)? {
        let name = doc.node(f)?.name.ok_or(Error::Schema)?;
        let value = doc.node(f)?.value;
        let kept = (doc.name_is(name, "conversation")? || doc.name_is(name, "max_tool_calls")?)
            && !matches!(value, Value::Null);
        if kept || (doc.name_is(name, "background")? && matches!(value, Value::Bool(true))) {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}
fn validate_part(view: RequestView<'_>, part: usize, answers: Answers<'_>, names: &mut RepeatedNames) -> Result<()> {
    let doc = view.document;
    let kind = doc.required(part, "type")?;
    if doc.string_is(kind, "encrypted")? {
        return Ok(());
    }
    if ["text", "reasoning", "reasoning_summary"]
        .iter()
        .try_fold(false, |yes, name| Ok::<_, Error>(yes || doc.string_is(kind, name)?))?
    {
        return super::string(doc, doc.required(part, "text")?);
    }
    if doc.string_is(kind, "tool_result")? {
        if doc.member(part, "result")?.is_none() {
            return tool_message(view, part, answers, names);
        }
        super::string(doc, doc.required(part, "tool_call_id")?)?;
        return Ok(());
    }
    if doc.string_is(kind, "opaque")? {
        return if super::is(doc, part, "protocol", "gemini")? {
            Ok(())
        } else {
            Err(Error::Unsupported)
        };
    }
    for name in MEDIA {
        if doc.string_is(kind, name)? {
            let source = doc.required(part, "source")?;
            if super::is(doc, source, "kind", "uri")? {
                super::string(doc, doc.required(source, "uri")?)?;
            } else if super::is(doc, source, "kind", "data")? {
                view.media
                    .get(doc, doc.required(source, "ref")?)?
                    .ok_or(Error::Position)?;
            } else {
                return Err(Error::Unsupported);
            }
            return Ok(());
        }
    }
    Err(Error::Unsupported)
}

pub(super) fn native(doc: &Document) -> Result<Option<usize>> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(None);
    };
    let Some(provider) = doc.member(x, "provider_parameters")? else {
        return Ok(None);
    };
    doc.member(provider, "gemini")
}
/// Whether `message` is a `system` or `developer` message.
pub(super) fn system(doc: &Document, message: usize) -> Result<bool> {
    Ok(super::is(doc, message, "role", "system")? || super::is(doc, message, "role", "developer")?)
}
/// Anthropic's `top_k`, which Gemini spells `topK`; null is unset.
pub(super) fn top_k(doc: &Document, x: Option<usize>) -> Result<Option<usize>> {
    let Some(provider) = x.map(|x| doc.member(x, "provider_parameters")).transpose()?.flatten() else {
        return Ok(None);
    };
    let top_k = doc
        .member(provider, "anthropic")?
        .map(|n| doc.member(n, "top_k"))
        .transpose()?;
    Ok(top_k
        .flatten()
        .filter(|&n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))))
}
