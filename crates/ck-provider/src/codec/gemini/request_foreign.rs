//! What a request of another protocol carries that Gemini has no place for, or states
//! differently. A Gemini client's request goes on as it was sent, so none of this applies to it.
use super::{is, request_schema::system, string};
use crate::codec::{
    Error, Result,
    chat::request::strings::{Entry, Strings},
    client_tools::{ClientTools, from_responses, kind_is, opaque_item, text},
    document::{Document, Value},
    encode::{self, Encoder},
    table::Table,
};
use crate::signature::{BlockKind, MAX_GEMINI_THOUGHT_SIGNATURE_LEN, is_recognized_gemini_signature};

/// Tool types a provider runs itself; Gemini has no form for them, so they leave the list.
const HOSTED: &[&str] = &[
    "web_search",
    "web_fetch",
    "code_execution",
    "code_interpreter",
    "file_search",
    "image_generation",
    "mcp",
    "tool_search",
];
/// Claude Code's billing line, which only Anthropic reads.
const BILLING: &str = "x-anthropic-billing-header:";

pub(super) fn gemini_source(doc: &Document) -> Result<bool> {
    source(doc, "gemini")
}
/// The root control `key`. Another protocol's null means unset; a Gemini client's goes back as
/// sent.
pub(super) fn control(doc: &Document, key: &str) -> Result<Option<usize>> {
    let Some(node) = doc.member(doc.root(), key)? else {
        return Ok(None);
    };
    let unset = matches!(doc.node(node)?.value, Value::Null) && !gemini_source(doc)?;
    Ok((!unset).then_some(node))
}
fn source(doc: &Document, protocol: &str) -> Result<bool> {
    doc.member(doc.root(), "x_ck")?
        .map_or(Ok(false), |x| is(doc, x, "original_protocol", protocol))
}
fn starts_with(doc: &Document, node: usize, prefix: &str) -> Result<bool> {
    let mut chars = doc.chars(node)?;
    for c in prefix.chars() {
        if chars.next_scalar()? != Some(c) {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Whether a client's replayed `value` is a Gemini thought signature. It carries no producer
/// tag, so only its own form says which provider made it.
fn gemini_signature(doc: &Document, value: usize) -> Result<bool> {
    if !matches!(doc.node(value)?.value, Value::String(_)) {
        return Ok(false);
    }
    let mut chars = doc.chars(value)?;
    // Base64 of protobuf field 2 starts with `E`; other providers' blobs are not copied out.
    if chars.next_scalar()? != Some('E') {
        return Ok(false);
    }
    // The validator's limit, checked before there is a copy to refuse.
    let mut length = 1;
    while let Some(c) = chars.next_scalar()? {
        length += c.len_utf8();
        if length > MAX_GEMINI_THOUGHT_SIGNATURE_LEN {
            return Ok(false);
        }
    }
    let mut text = String::with_capacity(length);
    let mut chars = doc.chars(value)?;
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(is_recognized_gemini_signature(text.as_bytes(), BlockKind::Unknown))
}
/// The Gemini signature of a reasoning item a Responses client replays. Stored history names its
/// producer instead and binds a signature to its part.
pub(in crate::codec) fn reasoning_signature(doc: &Document, message: usize) -> Result<Option<usize>> {
    for entry in doc.origins(message)? {
        if is(doc, entry, "kind", "responses_encrypted")? && doc.member(entry, "producer")?.is_none() {
            let value = doc.required(entry, "signature")?;
            return Ok(gemini_signature(doc, value)?.then_some(value));
        }
    }
    Ok(None)
}
/// The part of a replayed reasoning item that its Gemini signature signs, with the signature: the
/// last readable one, else the encrypted part, which is then sent as an empty text. None when the
/// signature goes on the call behind the item.
pub(super) fn signed_reasoning(doc: &Document, message: usize) -> Result<Option<(usize, usize)>> {
    let Some(signature) = reasoning_signature(doc, message)? else {
        return Ok(None);
    };
    let mut signed = None;
    for part in doc.children(doc.required(message, "content")?)? {
        if signed.is_none() || !is(doc, part, "type", "encrypted")? {
            signed = Some(part);
        }
    }
    Ok(match signed {
        Some(part) if is(doc, part, "type", "encrypted")? && signs_call(doc, message)? => None,
        signed => signed.map(|part| (part, signature)),
    })
}
/// Whether reasoning item `message`, which holds a signature and no text, signs the call behind
/// it: the item says so, since a thought without text may stand before an unsigned call. Only what
/// is not sent may stand between the two, and a second signature takes the call for itself.
fn signs_call(doc: &Document, message: usize) -> Result<bool> {
    let mut marked = false;
    for entry in doc.origins(message)? {
        marked |= doc.member(entry, "signs_call")?.is_some();
    }
    if !marked {
        return Ok(false);
    }
    let mut next = doc.node(message)?.next;
    while let Some(n) = next {
        if !is(doc, n, "role", "assistant")? {
            return Ok(false);
        }
        if has_calls(doc, n)? {
            return Ok(true);
        }
        if reasoning_signature(doc, n)?.is_some() || !blank(doc, n)? {
            return Ok(false);
        }
        next = doc.node(n)?.next;
    }
    Ok(false)
}
pub(super) fn has_calls(doc: &Document, message: usize) -> Result<bool> {
    let calls = doc.member(message, "tool_calls")?;
    Ok(calls
        .map(|c| doc.node(c))
        .transpose()?
        .is_some_and(|c| c.first.is_some()))
}
/// Whether `message` has no call, no signature and no content but empty text.
pub(super) fn empty(doc: &Document, message: usize) -> Result<bool> {
    Ok(!has_calls(doc, message)?
        && signed_reasoning(doc, message)?.is_none()
        && message_signature(doc, message)?.is_none()
        && blank(doc, message)?)
}
/// Whether the content of `message` is nothing but empty text and parts Gemini has no place for.
fn blank(doc: &Document, message: usize) -> Result<bool> {
    let Some(content) = doc.member(message, "content")? else {
        return Ok(true);
    };
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(doc.chars(content)?.next_scalar()?.is_none());
    }
    for part in doc.children(content)? {
        if unsent(doc, part)? {
            continue;
        }
        if !is(doc, part, "type", "text")? || doc.chars(doc.required(part, "text")?)?.next_scalar()?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}
/// The signature a Responses client replays on an assistant message item, with the text part it
/// signs: the message's last. Only a model turn carries a signature.
pub(super) fn message_signature(doc: &Document, message: usize) -> Result<Option<(usize, usize)>> {
    if !is(doc, message, "role", "assistant")? {
        return Ok(None);
    }
    for entry in doc.origins(message)? {
        if is(doc, entry, "protocol", "responses")?
            && is(doc, entry, "pointer", "/encrypted_content")?
            && let Some(value) = doc.member(entry, "value")?
            && gemini_signature(doc, value)?
        {
            let mut last = None;
            if let Some(content) = doc.member(message, "content")?
                && matches!(doc.node(content)?.value, Value::Array)
            {
                for part in doc.children(content)? {
                    if is(doc, part, "type", "text")? {
                        last = Some(part);
                    }
                }
            }
            return Ok(last.map(|part| (part, value)));
        }
    }
    Ok(None)
}
/// The message that holds content part `part`.
fn message_of(doc: &Document, part: usize) -> Result<Option<usize>> {
    match doc.node(part)?.parent {
        Some(content) => Ok(doc.node(content)?.parent),
        None => Ok(None),
    }
}
/// Whether `part` of another protocol's message is not sent: what [`unsent`] names, except the
/// text of a reasoning item with a Gemini signature, or its encrypted part when it has no text.
/// `signed` is what [`signed_reasoning`] finds in the message of `part`.
pub(super) fn omitted_part(doc: &Document, part: usize, signed: Option<(usize, usize)>) -> Result<bool> {
    if !unsent(doc, part)? {
        return Ok(false);
    }
    Ok(match signed {
        Some((signed, _)) => signed != part && is(doc, part, "type", "encrypted")?,
        None => true,
    })
}
/// Whether Gemini has no place for `part` of another protocol's message: reasoning no Gemini
/// signature is bound to, the billing line of a system prompt, and a Responses client's
/// `additional_tools`, which go to `tools`, and `web_search_call`, whose findings are in the
/// answer behind it.
fn unsent(doc: &Document, part: usize) -> Result<bool> {
    if gemini_source(doc)? {
        return Ok(false);
    }
    for kind in ["reasoning", "reasoning_summary", "encrypted", "redacted"] {
        if is(doc, part, "type", kind)? {
            return Ok(super::origin(doc, part, "signature")?.is_none());
        }
    }
    if is(doc, part, "type", "opaque")? && is(doc, part, "protocol", "responses")? {
        let item = doc.required(part, "value")?;
        return Ok(kind_is(doc, item, "additional_tools")? || kind_is(doc, item, "web_search_call")?);
    }
    Ok(match (message_of(doc, part)?, doc.member(part, "text")?) {
        (Some(message), Some(text)) => {
            system(doc, message)? && source(doc, "anthropic")? && starts_with(doc, text, BILLING)?
        }
        _ => false,
    })
}
/// Whether nothing of `message` is sent, so it neither writes a turn nor ends one.
pub(super) fn omitted(doc: &Document, message: usize) -> Result<bool> {
    let Some(role) = doc.member(message, "role")? else {
        return Ok(false);
    };
    if gemini_source(doc)? || doc.string_is(role, "tool")? || has_calls(doc, message)? {
        return Ok(false);
    }
    match doc.member(message, "content")? {
        // A Responses client's empty reasoning item arrives as a message with no part at all.
        Some(content)
            if matches!(doc.node(content)?.value, Value::Array)
                && (doc.node(content)?.first.is_some()
                    || doc.string_is(role, "assistant")? && source(doc, "responses")?) =>
        {
            let signed = signed_reasoning(doc, message)?;
            for part in doc.children(content)? {
                if !omitted_part(doc, part, signed)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}
/// Whether system `message` stands between calls and a tool message answering them. Gemini
/// takes the responses right after the calls, so it is written after them.
fn deferred(doc: &Document, message: usize) -> Result<bool> {
    if !system(doc, message)? {
        return Ok(false);
    }
    let mut next = doc.node(message)?.next;
    while let Some(n) = next {
        if !system(doc, n)? && !omitted(doc, n)? {
            return is(doc, n, "role", "tool");
        }
        next = doc.node(n)?.next;
    }
    Ok(false)
}
/// [`deferred`] for messages asked in order: a run of system messages shares one answer, so
/// the turn after it is looked for once.
#[derive(Default)]
pub(super) struct SystemRun(Option<bool>);
impl SystemRun {
    pub(super) fn deferred(&mut self, doc: &Document, message: usize) -> Result<bool> {
        if !system(doc, message)? {
            self.0 = None;
            return Ok(false);
        }
        if let Some(known) = self.0 {
            return Ok(known);
        }
        let found = deferred(doc, message)?;
        self.0 = Some(found);
        Ok(found)
    }
}
/// The sibling after `node` in the order turns are written; a part's is its next part.
pub(super) fn following(doc: &Document, node: usize) -> Result<Option<usize>> {
    let mut next = doc.node(node)?.next;
    let mut run = SystemRun::default();
    while let Some(n) = next {
        if !omitted(doc, n)? && !run.deferred(doc, n)? {
            break;
        }
        next = doc.node(n)?.next;
    }
    Ok(next)
}
/// Function tools, a Responses client's namespaces and custom tools, the hosted tools that leave
/// the list, and a choice Gemini can honour.
pub(super) fn tools(doc: &Document) -> Result<()> {
    let foreign = !gemini_source(doc)?;
    if let Some(tools) = control(doc, "tools")? {
        super::array(doc, tools)?;
        for tool in doc.children(tools)? {
            if is(doc, tool, "type", "function")? {
                string(doc, doc.required(doc.required(tool, "function")?, "name")?)?;
            } else if !(foreign && is(doc, tool, "type", "server")?) {
                // An Anthropic server tool's place; its declaration is checked below.
                return Err(Error::Unsupported);
            }
        }
    }
    let client = ClientTools::of(doc)?;
    if foreign {
        for entry in native_tools(doc)? {
            let kind = doc.required(doc.required(entry, "declaration")?, "type")?;
            let mut known =
                from_responses(doc)? && (doc.string_is(kind, "namespace")? || doc.string_is(kind, "custom")?);
            for prefix in HOSTED {
                known |= starts_with(doc, kind, prefix)?;
            }
            if !known {
                return Err(Error::Unsupported);
            }
        }
    }
    choice(doc, foreign, &client)
}
fn native_tools(doc: &Document) -> Result<Vec<usize>> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(Vec::new());
    };
    Ok(match doc.member(x, "tools")? {
        Some(tools) => doc.children(tools)?.collect(),
        None => Vec::new(),
    })
}
/// The object holding the `mode` and `tools` of an `allowed_tools` choice: Chat nests it,
/// Responses states it flat.
pub(super) fn allowed(doc: &Document, choice: usize) -> Result<Option<usize>> {
    Ok(match doc.member(choice, "allowed_tools")? {
        Some(nested) => Some(nested),
        None => is(doc, choice, "type", "allowed_tools")?.then_some(choice),
    })
}
/// The name of a tool choice or allowed tool: under `function`, or flat.
fn chosen_name(doc: &Document, choice: usize) -> Result<Option<usize>> {
    doc.member(doc.member(choice, "function")?.unwrap_or(choice), "name")
}
/// The namespace of a Responses client's call or tool choice.
pub(super) fn namespace(doc: &Document, holder: usize) -> Result<Option<usize>> {
    match from_responses(doc)? {
        true => doc.member(holder, "namespace"),
        false => Ok(None),
    }
}
/// Writes the function name of a tool choice or allowed tool.
pub(super) fn write_choice(doc: &Document, choice: usize, tools: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let name = chosen_name(doc, choice)?.ok_or(Error::Schema)?;
    write_name(doc, name, namespace(doc, choice)?, tools, e)
}
/// Writes the function name of a client's tool: the one `tools` gives it inside a namespace,
/// else its own.
pub(super) fn write_name(
    doc: &Document,
    name: usize,
    namespace: Option<usize>,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    match namespace {
        Some(namespace) => e.string(&tools.wire(&text(doc, namespace)?, &text(doc, name)?)),
        None => doc.write(name, e),
    }
}
/// Gemini takes `allowedFunctionNames` with mode ANY or VALIDATED; only ANY, Chat's
/// `required`, has a Chat counterpart. A forced tool must be a tool that is sent.
fn choice(doc: &Document, foreign: bool, client: &ClientTools) -> Result<()> {
    let Some(choice) = doc.member(doc.root(), "tool_choice")? else {
        return Ok(());
    };
    match doc.node(choice)?.value {
        Value::Object => {}
        Value::Null => return Ok(()),
        _ => {
            let known = doc.string_is(choice, "auto")? || doc.string_is(choice, "none")?;
            let required = doc.string_is(choice, "required")?;
            return match known || required && (!foreign || declares_functions(doc, client)?) {
                true => Ok(()),
                false => Err(Error::Unsupported),
            };
        }
    }
    let forced = match allowed(doc, choice)? {
        Some(allowed) => {
            if !is(doc, allowed, "mode", "required")? {
                return Err(Error::Unsupported);
            }
            doc.children(doc.required(allowed, "tools")?)?.collect()
        }
        None => vec![choice],
    };
    if !foreign {
        return Ok(());
    }
    doc.with_table(|table| {
        let functions = function_names(doc, table)?;
        for tool in forced {
            if !declared(doc, tool, client, &functions)? {
                return Err(Error::Unsupported);
            }
        }
        Ok(())
    })
}
/// The names of the declared functions.
fn function_names<'t>(doc: &Document, table: &'t mut Table<Entry>) -> Result<Strings<'t>> {
    let mut names = Strings::new(table);
    if let Some(tools) = doc.member(doc.root(), "tools")? {
        for tool in doc.children(tools)? {
            if let Some(function) = doc.member(tool, "function")? {
                names.push(doc, doc.required(function, "name")?, 0, tool)?;
            }
        }
    }
    names.sort();
    Ok(names)
}
/// Whether the tool that `choice` names is sent. A hosted or MCP tool may carry the name of a
/// function that is declared beside it.
fn declared(doc: &Document, choice: usize, client: &ClientTools, functions: &Strings<'_>) -> Result<bool> {
    let custom = is(doc, choice, "type", "custom")?;
    if !custom && !is(doc, choice, "type", "function")? {
        return Ok(false);
    }
    let name = chosen_name(doc, choice)?.ok_or(Error::Unsupported)?;
    if from_responses(doc)? {
        let namespace = match namespace(doc, choice)? {
            Some(namespace) => text(doc, namespace)?,
            None => String::new(),
        };
        return Ok(client
            .declared(&namespace, &text(doc, name)?)
            .is_some_and(|tool| tool.custom == custom));
    }
    Ok(!custom && functions.find(doc, name, 0, usize::MAX)?.next().transpose()?.is_some())
}
fn declares_functions(doc: &Document, client: &ClientTools) -> Result<bool> {
    if !client.is_empty() {
        return Ok(true);
    }
    let Some(tools) = doc.member(doc.root(), "tools")? else {
        return Ok(false);
    };
    for tool in doc.children(tools)? {
        if is(doc, tool, "type", "function")? {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Whether every tool of another protocol's request left the list, so neither the list nor a
/// choice among it is written.
pub(super) fn no_tools_left(doc: &Document, client: &ClientTools) -> Result<bool> {
    Ok(!gemini_source(doc)? && !native_tools(doc)?.is_empty() && !declares_functions(doc, client)?)
}
/// Whether a Responses client declares more than the functions of its `tools`.
fn beyond_functions(doc: &Document, client: &ClientTools) -> Result<bool> {
    if client.iter().any(|tool| tool.custom || !tool.namespace.is_empty()) {
        return Ok(true);
    }
    if from_responses(doc)? {
        for message in doc.children(doc.required(doc.root(), "messages")?)? {
            if let Some(item) = opaque_item(doc, message)?
                && kind_is(doc, item, "additional_tools")?
            {
                return Ok(!client.is_empty());
            }
        }
    }
    Ok(false)
}
/// Writes `,"tools":[...]` of another protocol's function tools. Their schemas are JSON
/// Schema, which Gemini takes as `parametersJsonSchema`; `strict` and other members have no
/// place in a declaration.
pub(super) fn declarations(
    doc: &Document,
    tools: Option<usize>,
    client: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    if beyond_functions(doc, client)? {
        e.bytes(b",\"tools\":[{\"functionDeclarations\":[")?;
        for (i, tool) in client.iter().enumerate() {
            e.bytes(if i == 0 { b"{" } else { b",{" })?;
            tool.write(doc, "parametersJsonSchema", e)?;
            e.bytes(b"}")?;
        }
        return e.bytes(b"]}]");
    }
    let Some(tools) = tools else {
        return Ok(());
    };
    if no_tools_left(doc, client)? {
        return Ok(());
    }
    if !declares_functions(doc, client)? {
        // The client's own empty list.
        return e.bytes(b",\"tools\":[]");
    }
    e.bytes(b",\"tools\":[{\"functionDeclarations\":[")?;
    let mut first = true;
    for tool in doc.children(tools)? {
        let Some(function) = doc.member(tool, "function")? else {
            continue;
        };
        e.bytes(if first { b"{\"name\":" } else { b",{\"name\":" })?;
        first = false;
        doc.write(doc.required(function, "name")?, e)?;
        for (name, wire) in [
            ("description", &b",\"description\":"[..]),
            ("parameters", b",\"parametersJsonSchema\":"),
        ] {
            if let Some(n) = doc.member(function, name)?
                && !matches!(doc.node(n)?.value, Value::Null)
            {
                e.bytes(wire)?;
                doc.write(n, e)?;
            }
        }
        e.bytes(b"}")?;
    }
    e.bytes(b"]}]")
}
/// Chat's penalties other than zero, which is what Gemini does without them.
pub(super) fn penalties(doc: &Document) -> Result<Vec<(&'static str, usize)>> {
    let mut set = Vec::new();
    for (name, wire) in [
        ("presence_penalty", "presencePenalty"),
        ("frequency_penalty", "frequencyPenalty"),
    ] {
        let Some(n) = doc.member(doc.root(), name)? else {
            continue;
        };
        if matches!(doc.node(n)?.value, Value::Null) {
            continue;
        }
        let text = encode::owned(|e| doc.write(n, e), |_| true)?.ok_or(Error::Limit)?;
        let zero = std::str::from_utf8(&text).ok().and_then(|t| t.parse::<f64>().ok()) == Some(0.0);
        if !zero {
            set.push((wire, n));
        }
    }
    Ok(set)
}
