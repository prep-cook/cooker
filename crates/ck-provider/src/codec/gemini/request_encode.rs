use super::request::originals;
use super::request_foreign::{self as foreign, SystemRun, omitted, omitted_part};
use crate::codec::{
    Error, RequestView, Result,
    client_tools::ClientTools,
    document::{Document, Value},
    encode::Encoder,
};
use calls::{function_call, function_response, function_results};
use generation::config;

#[path = "request_calls.rs"]
mod calls;
#[path = "request_generation.rs"]
mod generation;

pub(super) fn write(view: RequestView<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let root = doc.root();
    let x = doc.member(root, "x_ck")?;
    let wrapper = x
        .map(|x| doc.member(x, "gemini_count_wrapper"))
        .transpose()?
        .flatten()
        .is_some();
    if wrapper {
        e.bytes(b"{\"generateContentRequest\":")?;
    }
    let tools = ClientTools::of(doc)?;
    e.bytes(b"{\"contents\":[")?;
    contents(view, &tools, e)?;
    system_instruction(view, &tools, e)?;
    let native = super::request_schema::native(doc)?;
    config(doc, x, native, e)?;
    tool_declarations(doc, x, &tools, e)?;
    tool_config(doc, native, &tools, e)?;
    if !wrapper {
        originals(doc, root, None, e)?;
    }
    for entry in doc.origins(root)? {
        if doc
            .origin(entry)?
            .is_some_and(|(_, carrier)| carrier == Some("body_model"))
        {
            e.bytes(b",\"model\":")?;
            doc.write(doc.required(entry, "value")?, e)?;
        }
    }
    e.bytes(b"}")?;
    if wrapper {
        originals(doc, root, None, e)?;
        e.bytes(b"}")?;
    }
    Ok(())
}
/// Writes the turns of the messages after the system instruction.
fn contents(view: RequestView<'_>, tools: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let messages = doc.required(doc.root(), "messages")?;
    let mut first = true;
    // Consecutive Chat tool messages answer the preceding model turn's calls in one user turn;
    // `run` is that turn's first message and `open` whether the next message joins the turn.
    // The leading system messages are the system instruction; `pending` is the first one
    // waiting for the results it stands before.
    let (mut run, mut results, mut open) = (None, false, false);
    let (mut leading, mut pending) = (true, None);
    // The signature a replayed reasoning item holds for the model part after it.
    let mut carried = None;
    let mut system_run = SystemRun::default();
    for message in doc.children(messages)? {
        if omitted(doc, message)? {
            carried = foreign::carried_signature(doc, message)?.or(carried);
            continue;
        }
        leading &= super::request_schema::system(doc, message)?;
        if leading {
            continue;
        }
        if system_run.deferred(doc, message)? {
            pending.get_or_insert(message);
            continue;
        }
        let tool = super::is(doc, message, "role", "tool")?;
        let model = super::is(doc, message, "role", "assistant")?;
        // An empty message in an open turn is left out, so the signature waits for the next one.
        let signature = if open && empty(doc, message)? {
            None
        } else {
            carried.take().filter(|_| model)
        };
        if results && !tool {
            e.bytes(b"]}")?;
            write_deferred(view, pending.take(), Some(message), tools, e)?;
        }
        if !(results && tool || open) {
            comma(&mut first, e)?;
        }
        if tool && !results {
            e.bytes(b"{\"role\":\"user\",\"parts\":[")?;
            function_results(view, message, run, tools, e)?;
        } else if !tool {
            let joined = open;
            open = write_message(view, message, run, joined, signature, tools, e)?;
            if !joined {
                run = Some(message);
            }
        }
        results = tool;
    }
    if results {
        e.bytes(b"]}")?;
        write_deferred(view, pending, None, tools, e)?;
    }
    e.bytes(b"]")?;
    Ok(())
}
/// Writes `,"systemInstruction":...` from the leading system messages, in order.
fn system_instruction(view: RequestView<'_>, tools: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let (mut head_of, mut first) = (None, true);
    for message in doc.children(doc.required(doc.root(), "messages")?)? {
        if omitted(doc, message)? {
            continue;
        }
        if !super::request_schema::system(doc, message)? {
            break;
        }
        if head_of.is_none() {
            e.bytes(b",\"systemInstruction\":")?;
            head(doc, message, true, e)?;
            head_of = Some(message);
        }
        write_parts(view, message, None, &mut first, None, tools, e)?;
    }
    if let Some(message) = head_of {
        e.bytes(b"]")?;
        originals(doc, message, None, e)?;
        e.bytes(b"}")?;
    }
    Ok(())
}
/// Writes, after the results they stood before, the system messages from `from` up to `until`.
fn write_deferred(
    view: RequestView<'_>,
    from: Option<usize>,
    until: Option<usize>,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let (mut next, mut system_run) = (from, SystemRun::default());
    while let Some(message) = next
        && next != until
    {
        if !omitted(view.document, message)? && system_run.deferred(view.document, message)? {
            e.bytes(b",")?;
            write_message(view, message, None, false, None, tools, e)?;
        }
        next = view.document.node(message)?.next;
    }
    Ok(())
}
/// Writes `,"tools":[...]`: Chat function declarations, then native tool groups.
fn tool_declarations(doc: &Document, x: Option<usize>, client: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let tools = doc.member(doc.root(), "tools")?;
    if !foreign::gemini_source(doc)? {
        return foreign::declarations(doc, tools, client, e);
    }
    let Some(tools) = tools else {
        return Ok(());
    };
    e.bytes(b",\"tools\":[")?;
    let mut first = true;
    if doc.node(tools)?.first.is_some() {
        e.bytes(b"{\"functionDeclarations\":[")?;
        let mut first_function = true;
        for tool in doc.children(tools)? {
            comma(&mut first_function, e)?;
            doc.write(doc.required(tool, "function")?, e)?;
        }
        e.bytes(b"]}")?;
        first = false;
    }
    if let Some(native) = x.map(|x| doc.member(x, "tools")).transpose()?.flatten() {
        for tool in doc.children(native)? {
            comma(&mut first, e)?;
            doc.write(tool, e)?;
        }
    }
    e.bytes(b"]")
}
/// Writes the native members other than `generationConfig`, then `,"toolConfig":...` for a
/// canonical `tool_choice`, sharing the object with a native `toolConfig` object's members.
fn tool_config(doc: &Document, provider: Option<usize>, tools: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let native = match provider.map(|n| doc.member(n, "toolConfig")).transpose()?.flatten() {
        Some(n) if matches!(doc.node(n)?.value, Value::Object) => Some(n),
        _ => None,
    };
    if let Some(provider) = provider {
        let skip: &[&str] = if native.is_some() {
            &["generationConfig", "toolConfig"]
        } else {
            &["generationConfig"]
        };
        super::members(doc, provider, skip, e)?;
    }
    let mut choice = doc.member(doc.root(), "tool_choice")?;
    let null = choice
        .map(|n| doc.node(n))
        .transpose()?
        .is_some_and(|n| matches!(n.value, Value::Null));
    if null || foreign::no_tools_left(doc, tools)? {
        choice = None;
    }
    if choice.is_none() && native.is_none() {
        return Ok(());
    }
    e.bytes(b",\"toolConfig\":{")?;
    let mut first = true;
    if let Some(choice) = choice {
        first = false;
        function_calling(doc, choice, tools, e)?;
    }
    if let Some(native) = native {
        for n in doc.children(native)? {
            comma(&mut first, e)?;
            doc.write_name(doc.node(n)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            doc.write(n, e)?;
        }
    }
    e.bytes(b"}")
}
/// Writes `"functionCallingConfig":{...}` for a canonical `tool_choice`.
fn function_calling(doc: &Document, choice: usize, tools: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"\"functionCallingConfig\":{")?;
    if matches!(doc.node(choice)?.value, Value::Object) {
        e.bytes(b"\"mode\":\"ANY\",\"allowedFunctionNames\":[")?;
        match foreign::allowed(doc, choice)? {
            Some(allowed) => {
                for (i, tool) in doc.children(doc.required(allowed, "tools")?)?.enumerate() {
                    e.bytes(if i == 0 { b"" } else { b"," })?;
                    foreign::write_choice(doc, tool, tools, e)?;
                }
            }
            None => foreign::write_choice(doc, choice, tools, e)?,
        }
        e.bytes(b"]")?;
    } else {
        e.bytes(b"\"mode\":")?;
        e.string(if doc.string_is(choice, "none")? {
            "NONE"
        } else if doc.string_is(choice, "required")? {
            "ANY"
        } else if doc.string_is(choice, "auto")? {
            "AUTO"
        } else {
            return Err(Error::Unsupported);
        })?;
    }
    e.bytes(b"}")
}
fn comma(first: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if !*first {
        e.bytes(b",")?;
    }
    *first = false;
    Ok(())
}
/// Writes a content turn, or with `joined` adds the parts to the open one; `previous` is the
/// first message of the open turn, or else of the model turn its tool results answer, and
/// `signature` a replayed one for the first part. Returns whether the next message joins this
/// turn.
fn write_message(
    view: RequestView<'_>,
    message: usize,
    previous: Option<usize>,
    joined: bool,
    signature: Option<usize>,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<bool> {
    let doc = view.document;
    if !joined {
        head(doc, message, false, e)?;
    }
    let mut first = !joined;
    if !(joined && empty(doc, message)?) {
        write_parts(view, message, previous, &mut first, signature, tools, e)?;
    }
    let start = previous.filter(|_| joined).unwrap_or(message);
    if super::request_schema::next_in_turn(doc, start, message)?.is_some() {
        return Ok(true);
    }
    // Only a Gemini client's turns carry Gemini originals, and those are never joined.
    e.bytes(b"]")?;
    originals(doc, message, None, e)?;
    e.bytes(b"}")?;
    Ok(false)
}
/// Whether `message` has no call and no content but empty text.
fn empty(doc: &Document, message: usize) -> Result<bool> {
    let calls = doc.member(message, "tool_calls")?;
    if calls
        .map(|c| doc.node(c))
        .transpose()?
        .is_some_and(|c| c.first.is_some())
    {
        return Ok(false);
    }
    let Some(content) = doc.member(message, "content")? else {
        return Ok(true);
    };
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(doc.chars(content)?.next_scalar()?.is_none());
    }
    for part in doc.children(content)? {
        if omitted_part(doc, part)? {
            continue;
        }
        if !super::is(doc, part, "type", "text")? || doc.chars(doc.required(part, "text")?)?.next_scalar()?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Writes a message's parts into the open turn; `carried` signs the first of them.
fn write_parts(
    view: RequestView<'_>,
    message: usize,
    previous: Option<usize>,
    first: &mut bool,
    mut carried: Option<usize>,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    // A message that joins an open turn follows that turn's calls, so only one that opens a turn
    // holds its first call.
    let mut opens = *first;
    // A null content beside tool calls carries no text.
    let content = match doc.member(message, "content")? {
        Some(n) if matches!(doc.node(n)?.value, Value::Null) => None,
        content => content,
    };
    let calls = doc.member(message, "tool_calls")?;
    let order = super::origin(doc, message, "parts")?;
    if let Some(order) = order {
        for entry in doc.children(doc.required(order, "parts")?)? {
            let (part, _) = doc.origin(entry)?.ok_or(Error::Schema)?;
            if doc.node(part)?.parent != content && doc.node(part)?.parent != calls {
                continue;
            }
            comma(first, e)?;
            write_part(view, part, Some(entry), None, false, tools, e)?;
        }
    }
    let own = foreign::message_signature(doc, message)?;
    if let Some(content) = content {
        if matches!(doc.node(content)?.value, Value::Array) {
            // A block of results is written at its first part, ordered by call.
            let mut block = false;
            for part in doc.children(content)? {
                let result = super::request_schema::is_result(doc, part)?;
                let written = result && block;
                block = result;
                if written || super::origin(doc, part, "part")?.is_some() || omitted_part(doc, part)? {
                    continue;
                }
                comma(first, e)?;
                if result {
                    function_results(view, part, previous, tools, e)?;
                } else {
                    let replayed = carried.take();
                    let own = own.and_then(|(text, signature)| (text == part).then_some(signature));
                    write_part(view, part, None, own.or(replayed), false, tools, e)?;
                }
            }
        } else {
            comma(first, e)?;
            e.bytes(b"{\"text\":")?;
            doc.write(content, e)?;
            if let Some(signature) = carried.take() {
                e.bytes(b",\"thoughtSignature\":")?;
                doc.write(signature, e)?;
            }
            e.bytes(b"}")?;
        }
    }
    if let Some(calls) = calls {
        for call in doc.children(calls)? {
            if super::origin(doc, call, "part")?.is_some() {
                continue;
            }
            comma(first, e)?;
            write_part(view, call, None, carried.take(), std::mem::take(&mut opens), tools, e)?;
        }
    }
    Ok(())
}
/// Writes `{"role":...,"parts":[` of a content turn; the source spelling wins, and a recorded
/// null role was absent.
fn head(doc: &Document, message: usize, system: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    if let Some(entry) = super::origin(doc, message, "role")? {
        let role = doc.required(entry, "value")?;
        if !matches!(doc.node(role)?.value, Value::Null) {
            e.bytes(b"\"role\":")?;
            doc.write(role, e)?;
            e.bytes(b",")?;
        }
    } else if !system {
        e.bytes(b"\"role\":")?;
        e.string(if super::is(doc, message, "role", "assistant")? {
            "model"
        } else {
            "user"
        })?;
        e.bytes(b",")?;
    }
    e.bytes(b"\"parts\":[")
}
fn write_part(
    view: RequestView<'_>,
    part: usize,
    order: Option<usize>,
    replayed: Option<usize>,
    first_call: bool,
    tools: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let kind = doc.required(part, "type")?;
    let flag = |name| -> Result<bool> { Ok(order.map(|n| doc.member(n, name)).transpose()?.flatten().is_some()) };
    e.bytes(b"{")?;
    let mut first = false;
    let call = doc.string_is(kind, "function")? || doc.string_is(kind, "custom")?;
    if call {
        function_call(doc, part, flag("synthetic_id")?, tools, e)?;
    } else if doc.string_is(kind, "tool_result")? {
        function_response(doc, part, flag("synthetic_id")?, e)?;
    } else if doc.string_is(kind, "text")? || doc.string_is(kind, "reasoning")? {
        first = flag("signature_only")?;
        if !first {
            e.bytes(b"\"text\":")?;
            doc.write(doc.required(part, "text")?, e)?;
            if doc.string_is(kind, "reasoning")? {
                e.bytes(b",\"thought\":true")?;
            }
        }
    } else if doc.string_is(kind, "opaque")? {
        first = true;
        let value = doc.required(part, "value")?;
        for n in doc.children(value)? {
            comma(&mut first, e)?;
            doc.write_name(doc.node(n)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            doc.write(n, e)?;
        }
    } else {
        media(view, part, e)?;
    }
    thought_signature(doc, part, first_call, replayed, &mut first, e)?;
    // Original members are comma-prefixed; an empty native part needs a separate first member.
    for entry in doc.origins(part)? {
        if doc.origin(entry)?.is_some_and(|(_, carrier)| carrier.is_none())
            && super::is(doc, entry, "protocol", "gemini")?
        {
            let pointer = doc.required(entry, "pointer")?;
            let Value::String(text) = doc.node(pointer)?.value else {
                return Err(Error::Schema);
            };
            if doc.string_is(kind, "reasoning")? && doc.string_is(pointer, "/thought")? {
                continue;
            }
            comma(&mut first, e)?;
            doc.write_name(doc.pointer_name(text)?, e)?;
            e.bytes(b":")?;
            doc.write(doc.required(entry, "value")?, e)?;
        }
    }
    e.bytes(b"}")
}
/// Writes the part's `thoughtSignature`: the one the server bound to it, else one the client
/// replays. Gemini 3 refuses a turn whose first call has no signature; such a call of another
/// protocol takes Google's marker, which is valid on no later call.
fn thought_signature(
    doc: &Document,
    part: usize,
    first_call: bool,
    replayed: Option<usize>,
    first: &mut bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let mut bound = false;
    for entry in doc.origins(part)? {
        if doc
            .origin(entry)?
            .is_some_and(|(_, carrier)| carrier == Some("signature"))
        {
            bound = true;
            comma(first, e)?;
            e.bytes(b"\"thoughtSignature\":")?;
            doc.write(doc.required(entry, "signature")?, e)?;
        }
    }
    if bound {
        return Ok(());
    }
    if let Some(signature) = replayed {
        comma(first, e)?;
        e.bytes(b"\"thoughtSignature\":")?;
        doc.write(signature, e)?;
    } else if first_call && !foreign::gemini_source(doc)? {
        comma(first, e)?;
        e.bytes(b"\"thoughtSignature\":\"skip_thought_signature_validator\"")?;
    }
    Ok(())
}
/// Writes `"inlineData":{...}` from a registered payload or `"fileData":{...}` from a URI.
fn media(view: RequestView<'_>, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let source = doc.required(part, "source")?;
    let inline = super::is(doc, source, "kind", "data")?;
    e.bytes(if inline { b"\"inlineData\":{" } else { b"\"fileData\":{" })?;
    e.bytes(if inline { b"\"data\":" } else { b"\"fileUri\":" })?;
    if inline {
        view.media.write_base64(doc, doc.required(source, "ref")?, e)?;
    } else {
        doc.write(doc.required(source, "uri")?, e)?;
    }
    if let Some(mime) = doc.member(part, "mime")? {
        e.bytes(b",\"mimeType\":")?;
        doc.write(mime, e)?;
    }
    originals(doc, source, None, e)?;
    e.bytes(b"}")
}
