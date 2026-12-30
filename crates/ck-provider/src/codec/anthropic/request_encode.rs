use crate::codec::chat::request::{gemini, json_schema};
use crate::codec::client_tools::ClientTools;
use crate::codec::{
    Error, Operation, RequestView, Result,
    document::{Document, Value},
    encode::Encoder,
    provenance,
};
mod output_config;
#[path = "request_replay.rs"]
mod replay;
mod turns;
use super::request::{Sampling, thinking::Thinking};
use super::request_parameters;
use output_config::output_config;

pub(super) fn write(
    view: RequestView<'_>,
    egress: &super::request::Egress,
    policy: &super::request::Budget,
    sampling: Option<Sampling>,
    client: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    let thinking = Thinking::read(doc, x, egress.default_max_tokens, policy, sampling.is_some())?;
    let active = sampling.is_some() && thinking.active(doc)?;
    let fields_to_keep = request_parameters::sampling_fields(doc, sampling, active)?;
    e.bytes(b"{")?;
    if fields(doc, x, sampling.is_some(), fields_to_keep, e)? {
        e.bytes(b",")?;
    }
    messages(view, client, e)?;
    egress.fill_max_tokens(view, e)?;
    super::compaction::write_request(view, e)?;
    if view.operation == Operation::Generate {
        e.bytes(b",\"stream\":")?;
        e.bytes(if egress.upstream_stream { b"true" } else { b"false" })?;
    }
    thinking.write(doc, e)?;
    let top_k = sampling.map(|sampling| !active && sampling != Sampling::Unsupported);
    provider_parameters(doc, x, top_k, e)?;
    output_config(doc, x, &thinking, e)?;
    let declared = if client.is_empty() {
        tools(doc, root, x, e)?;
        has_tools(doc, doc.member(root, "tools")?)?
    } else {
        super::request_tools::write(doc, client, e)?
    };
    if declared || super::is(doc, x, "original_protocol", "anthropic")? {
        tool_choice(doc, root, client, e)?;
    }
    originals(doc, root, e)?;
    e.bytes(b"}")
}
fn provider_parameters(doc: &Document, x: usize, top_k: Option<bool>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let Some(provider) = doc.member(x, "provider_parameters")? else {
        return Ok(());
    };
    if let Some(native) = doc.member(provider, "anthropic")? {
        for field in doc.children(native)? {
            let name = doc.node(field)?.name.ok_or(Error::Schema)?;
            if doc.name_is(name, "output_config")? || (top_k == Some(false) && doc.name_is(name, "top_k")?) {
                continue;
            }
            e.bytes(b",")?;
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            doc.write(field, e)?;
        }
    }
    if top_k == Some(true)
        && let Some(top_k) = request_parameters::gemini_top_k(doc, provider)?
    {
        e.bytes(b",\"top_k\":")?;
        doc.write(top_k, e)?;
    }
    Ok(())
}
/// Writes the top-level fields that map one to one, renaming `stop`; returns whether any
/// field was written.
fn fields(doc: &Document, x: usize, enabled: bool, sampling: (bool, bool), e: &mut Encoder<'_, '_>) -> Result<bool> {
    let native = super::is(doc, x, "original_protocol", "anthropic")?;
    let mut first = true;
    for field in doc.children(doc.root())? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if request_parameters::omit(doc, name, enabled, sampling)? {
            continue;
        }
        if [
            "x_ck",
            "messages",
            "stream",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "response_format",
            "max_completion_tokens",
            "store",
            "user",
            "safety_identifier",
            "prompt_cache_key",
            "prompt_cache_retention",
            "client_metadata",
            "stream_options",
        ]
        .iter()
        .try_fold(false, |yes, key| Ok::<_, Error>(yes || doc.name_is(name, key)?))?
        {
            continue;
        }
        if !native && (doc.name_is(name, "metadata")? || doc.name_is(name, "service_tier")?) {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        if doc.name_is(name, "stop")? {
            e.string("stop_sequences")?;
        } else {
            doc.write_name(name, e)?;
        }
        e.bytes(b":")?;
        if doc.name_is(name, "stop")? && !matches!(doc.node(field)?.value, Value::Array) {
            e.bytes(b"[")?;
            doc.write(field, e)?;
            e.bytes(b"]")?;
        } else {
            doc.write(field, e)?;
        }
    }
    Ok(!first)
}
/// Use original message and block indices for replay, even across skipped history.
fn messages(view: RequestView<'_>, client: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let root = doc.root();
    let messages = doc.required(root, "messages")?;
    let x = doc.required(root, "x_ck")?;
    let native = super::is(doc, x, "original_protocol", "anthropic")?;
    let unbound_replay = replay::unbound(doc, x)?;
    let mut leading = 0;
    for message in doc.children(messages)? {
        if !super::content::system(doc, message)? || (native && leading != 0) {
            break;
        }
        leading += 1;
    }
    if leading != 0 {
        e.bytes(b"\"system\":")?;
        if leading == 1 {
            let first = doc.node(messages)?.first.ok_or(Error::Schema)?;
            content(
                view,
                doc.required(first, "content")?,
                At {
                    message: 0,
                    unbound_replay,
                },
                e,
            )?;
        } else {
            turns::system_blocks(view, messages, leading, unbound_replay, e)?;
        }
        e.bytes(b",")?;
    }
    e.bytes(b"\"messages\":[")?;
    let mut first_message = true;
    let mut resume = super::compaction::replay_from(doc)?.unwrap_or(0);
    for (message_index, message) in doc.children(messages)?.enumerate().skip(leading) {
        let at = At {
            message: message_index as u64,
            unbound_replay,
        };
        if at.message < resume || replay::empty_assistant(doc, message, at)? {
            continue;
        }
        if !first_message {
            e.bytes(b",")?;
        }
        first_message = false;
        message_value(view, message, at, client, e)?;
        if !native
            && let Some(calls) = doc.member(message, "tool_calls")?
            && doc.node(calls)?.first.is_some()
        {
            resume = turns::after_calls(view, message, at, e)?;
        }
    }
    e.bytes(b"]")
}

fn tools(doc: &Document, root: usize, x: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let Some(tools) = doc.member(root, "tools")? else {
        return Ok(());
    };
    if doc.node(tools)?.first.is_none() && !super::is(doc, x, "original_protocol", "anthropic")? {
        return Ok(());
    }
    e.bytes(b",\"tools\":[")?;
    for (index, tool) in doc.children(tools)?.enumerate() {
        if index != 0 {
            e.bytes(b",")?;
        }
        if super::is(doc, tool, "type", "server")? {
            let declarations = doc.required(x, "tools")?;
            let entry = declaration(doc, declarations, tool)?.ok_or(Error::Schema)?;
            let declaration = doc.required(entry, "declaration")?;
            e.bytes(b"{")?;
            for (index, field) in doc.children(declaration)?.enumerate() {
                if index != 0 {
                    e.bytes(b",")?;
                }
                doc.write_name(doc.node(field)?.name.ok_or(Error::Schema)?, e)?;
                e.bytes(b":")?;
                doc.write(field, e)?;
            }
            originals(doc, tool, e)?;
            e.bytes(b"}")?;
        } else {
            let function = doc.required(tool, "function")?;
            e.bytes(b"{")?;
            if json_schema::from_gemini(doc)? {
                json_schema::write_function(doc, function, ("input_schema", None), e)?;
                originals(doc, tool, e)?;
                e.bytes(b"}")?;
                continue;
            }
            for (i, field) in doc.children(function)?.enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                let name = doc.node(field)?.name.ok_or(Error::Schema)?;
                if doc.name_is(name, "parameters")? {
                    e.string("input_schema")?;
                } else {
                    doc.write_name(name, e)?;
                }
                e.bytes(b":")?;
                doc.write(field, e)?;
            }
            if doc.member(function, "parameters")?.is_none() {
                e.bytes(br#","input_schema":{"type":"object"}"#)?;
            }
            originals(doc, tool, e)?;
            e.bytes(b"}")?;
        }
    }
    e.bytes(b"]")?;
    Ok(())
}
/// The x_ck.tools entry bound to a server tool, found through the tool's own bindings.
pub(super) fn declaration(doc: &Document, declarations: usize, tool: usize) -> Result<Option<usize>> {
    for entry in doc.origins(tool)? {
        if doc.node(entry)?.parent == Some(declarations) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}
pub(super) fn has_tools(doc: &Document, tools: Option<usize>) -> Result<bool> {
    Ok(tools
        .map(|n| doc.node(n))
        .transpose()?
        .is_some_and(|array| array.first.is_some()))
}
fn tool_choice(doc: &Document, root: usize, client: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<()> {
    let choice = doc.member(root, "tool_choice")?;
    let parallel = doc.member(root, "parallel_tool_calls")?;
    if choice.is_none() && parallel.is_none() {
        return Ok(());
    }
    e.bytes(b",\"tool_choice\":{\"type\":")?;
    let mut none = false;
    if let Some(choice) = choice {
        if !client.is_empty() && matches!(doc.node(choice)?.value, Value::Object) {
            let (mode, names) = super::request_tools::choice(doc, choice, client)?;
            e.string(mode)?;
            if mode == "tool" {
                e.bytes(b",\"name\":")?;
                e.string(names[0])?;
            }
        } else if matches!(doc.node(choice)?.value, Value::Object) {
            e.string("tool")?;
            let function = super::request_schema::forced_function(doc, choice)?;
            super::member(doc, function, "name", e)?;
            originals(doc, choice, e)?;
        } else {
            none = doc.string_is(choice, "none")?;
            e.string(if doc.string_is(choice, "required")? {
                "any"
            } else if none {
                "none"
            } else {
                "auto"
            })?;
            originals(doc, choice, e)?;
        }
    } else {
        e.string("auto")?;
    }
    if let Some(parallel) = parallel {
        let Value::Bool(value) = doc.node(parallel)?.value else {
            return Err(Error::Schema);
        };
        // A choice of no tool takes no other member upstream.
        if !none {
            e.bytes(b",\"disable_parallel_tool_use\":")?;
            e.bytes(if value { b"false" } else { b"true" })?;
        }
    }
    e.bytes(b"}")?;
    Ok(())
}
/// A message's position, and whether any replay entry is matched by position rather than binding.
#[derive(Clone, Copy)]
struct At {
    message: u64,
    unbound_replay: bool,
}
fn message_value(
    view: RequestView<'_>,
    message: usize,
    at: At,
    client: &ClientTools,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    e.bytes(b"{\"role\":")?;
    let tool_result = super::is(doc, message, "role", "tool")?;
    let native = super::is(doc, doc.required(doc.root(), "x_ck")?, "original_protocol", "anthropic")?;
    if tool_result || (!native && super::content::system(doc, message)?) {
        e.string("user")?;
    } else {
        doc.write(doc.required(message, "role")?, e)?;
    }
    e.bytes(b",\"content\":")?;
    if tool_result {
        e.bytes(b"[")?;
        turns::result_block(view, message, at, e)?;
        e.bytes(b"]")?;
    } else if let Some(calls) = doc.member(message, "tool_calls")? {
        e.bytes(b"[")?;
        let content = doc.member(message, "content")?;
        let mut part = content.and_then(|n| doc.node(n).ok().and_then(|n| n.first));
        let string_content = content.filter(|n| {
            matches!(
                doc.node(*n).map(|n| n.value),
                Ok(Value::String(_) | Value::Text(_) | Value::Fragments | Value::Utf8Media)
            )
        });
        let mut call = doc.node(calls)?.first;
        let mut first = true;
        let mut block_index = 0;
        if let Some(text) = string_content {
            e.bytes(b"{\"type\":\"text\",\"text\":")?;
            doc.write(text, e)?;
            e.bytes(b"}")?;
            first = false;
            block_index += 1;
        }
        while part.is_some() || call.is_some() {
            let use_call = if let Some(call) = call {
                call_position(doc, call)?.is_some_and(|position| position <= block_index) || part.is_none()
            } else {
                false
            };
            let node = if use_call { call } else { part }.ok_or(Error::Schema)?;
            if use_call {
                call = doc.node(node)?.next;
            } else {
                part = doc.node(node)?.next;
            }
            if use_call || !replay::omit(doc, node, at, block_index)? {
                if !first {
                    e.bytes(b",")?;
                }
                first = false;
                if use_call {
                    turns::tool_call(doc, node, client, e)?;
                } else {
                    part_value(view, node, at, block_index, e)?;
                }
            }
            block_index += 1;
        }
        e.bytes(b"]")?;
    } else if let Some(value) = doc.member(message, "content")? {
        content(view, value, at, e)?;
    } else {
        e.bytes(b"[]")?;
    }
    originals(doc, message, e)?;
    e.bytes(b"}")
}
pub(super) fn call_position(doc: &Document, call: usize) -> Result<Option<u64>> {
    super::content::history(doc, call)?
        .map(|entry| doc.unsigned(doc.required(entry, "block_index")?))
        .transpose()
}
fn content(view: RequestView<'_>, node: usize, at: At, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    if !matches!(doc.node(node)?.value, Value::Array) {
        return doc.write(node, e);
    }
    e.bytes(b"[")?;
    parts(view, node, at, &mut true, e)?;
    e.bytes(b"]")
}
fn parts(view: RequestView<'_>, node: usize, at: At, first: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    for (index, part) in doc.children(node)?.enumerate() {
        if replay::omit(doc, part, at, index as u64)? {
            continue;
        }
        if !*first {
            e.bytes(b",")?;
        }
        *first = false;
        part_value(view, part, at, index as u64, e)?;
    }
    Ok(())
}
fn part_value(view: RequestView<'_>, part: usize, at: At, block_index: u64, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    let kind = doc.required(part, "type")?;
    if doc.string_is(kind, "opaque")? {
        return opaque_part(doc, part, e);
    }
    e.bytes(b"{\"type\":")?;
    if doc.string_is(kind, "reasoning")? {
        e.string("thinking")?;
        e.bytes(b",\"thinking\":")?;
        doc.write(doc.required(part, "text")?, e)?;
        if let Some(signature) = replay::signature(doc, part, at, block_index)? {
            e.bytes(b",\"signature\":")?;
            doc.write(signature, e)?;
        }
    } else if doc.string_is(kind, "redacted")? {
        e.string("redacted_thinking")?;
        super::member(doc, part, "data", e)?;
    } else if doc.string_is(kind, "image")? || doc.string_is(kind, "document")? {
        media_source(view, part, kind, e)?;
    } else if doc.string_is(kind, "tool_result")? {
        if let Some(entry) = super::content::history(doc, part)?
            && let Some(native) = doc.member(entry, "native_type")?
        {
            doc.write(native, e)?;
        } else {
            e.string("tool_result")?;
        }
        e.bytes(b",\"tool_use_id\":")?;
        doc.write(doc.required(part, "tool_call_id")?, e)?;
        if let Some(value) = doc.member(part, "content")? {
            e.bytes(b",\"content\":")?;
            if shape(doc, part, "string")? {
                let text = doc.node(value)?.first.ok_or(Error::Schema)?;
                doc.write(doc.required(text, "text")?, e)?;
            } else if shape(doc, part, "object")? {
                let item = doc.node(value)?.first.ok_or(Error::Schema)?;
                doc.write(doc.required(item, "value")?, e)?;
            } else {
                content(view, value, at, e)?;
            }
        }
        gemini::write_outcome(doc, part, "content", e)?;
        super::member(doc, part, "is_error", e)?;
    } else {
        doc.write(kind, e)?;
        super::member(doc, part, "text", e)?;
    }
    originals(doc, part, e)?;
    e.bytes(b"}")
}
/// Writes an unknown block with the cache directive normalization moved to the Anthropic
/// isolated map.
fn opaque_part(doc: &Document, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let value = doc.required(part, "value")?;
    if !matches!(doc.node(value)?.value, Value::Object) || doc.node(value)?.first.is_none() {
        return doc.write(value, e);
    }
    e.bytes(b"{")?;
    for (index, field) in doc.children(value)?.enumerate() {
        if index != 0 {
            e.bytes(b",")?;
        }
        doc.write_name(doc.node(field)?.name.ok_or(Error::Schema)?, e)?;
        e.bytes(b":")?;
        doc.write(field, e)?;
    }
    originals(doc, part, e)?;
    e.bytes(b"}")
}
fn media_source(view: RequestView<'_>, part: usize, kind: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = view.document;
    doc.write(kind, e)?;
    let source = doc.required(part, "source")?;
    e.bytes(b",\"source\":{\"type\":")?;
    if super::is(doc, source, "kind", "data")? {
        let text = doc.member(source, "anthropic_text")?.is_some();
        e.string(if text { "text" } else { "base64" })?;
        if let Some(mime) = doc.member(part, "mime")? {
            e.bytes(b",\"media_type\":")?;
            doc.write(mime, e)?;
        }
        e.bytes(b",\"data\":")?;
        // `media_type` carries the MIME, so a base64 source never takes a data URI prefix.
        let data = doc.required(source, "ref")?;
        if text {
            view.media.write_value(doc, data, (None, false), e)?;
        } else {
            view.media.write_base64(doc, data, e)?;
        }
    } else if super::is(doc, source, "kind", "uri")? {
        e.string("url")?;
        e.bytes(b",\"url\":")?;
        doc.write(doc.required(source, "uri")?, e)?;
    } else {
        e.string("file")?;
        super::member(doc, source, "file_id", e)?;
    }
    originals(doc, source, e)?;
    e.bytes(b"}")?;
    Ok(())
}
fn shape(doc: &Document, parent: usize, expected: &str) -> Result<bool> {
    let x = doc.required(doc.root(), "x_ck")?;
    let original = doc.member(x, "original")?;
    // Provenance bound to this node, not the whole original list.
    for entry in doc.origins(parent)? {
        if original.is_some()
            && doc.node(entry)?.parent == original
            && doc.origin(entry)? == Some((parent, Some("shape")))
        {
            return doc.string_is(doc.required(entry, "value")?, expected);
        }
    }
    Ok(false)
}
/// Writes the members bound to `parent` that only Anthropic reads: Anthropic-source original
/// fields and the Anthropic isolated map. Another protocol's original fields never reach an
/// Anthropic upstream (owner ruling Q3, 2026-11-16).
fn originals(doc: &Document, parent: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let x = doc.required(doc.root(), "x_ck")?;
    // Provenance bound to this node, not the whole list.
    let bound = |list: Option<usize>, entry: usize| -> Result<bool> {
        Ok(list.is_some() && doc.node(entry)?.parent == list && doc.origin(entry)? == Some((parent, None)))
    };
    let original = doc.member(x, "original")?;
    for entry in doc.origins(parent)? {
        if !bound(original, entry)? || !super::is(doc, entry, "protocol", "anthropic")? {
            continue;
        }
        let pointer = doc.required(entry, "pointer")?;
        let mut chars = doc.chars(pointer)?;
        if chars.next_scalar()? != Some('/') {
            return Err(Error::Schema);
        }
        e.bytes(b",\"")?;
        while let Some(c) = chars.next_scalar()? {
            let c = if c == '~' {
                match chars.next_scalar()? {
                    Some('0') => '~',
                    Some('1') => '/',
                    _ => return Err(Error::Schema),
                }
            } else {
                c
            };
            e.escaped(c.encode_utf8(&mut [0; 4]))?;
        }
        e.bytes(b"\":")?;
        doc.write(doc.required(entry, "value")?, e)?;
    }
    let cache = provenance::isolated(doc, "anthropic", "cache_control")?;
    for entry in doc.origins(parent)? {
        // Chat ingress records an absolute pointer; the member name is fixed.
        // A normalized mutation that deleted the value wins over the recorded directive.
        if bound(cache, entry)?
            && let Some(value) = doc.member(entry, "value")?
        {
            e.bytes(b",\"cache_control\":")?;
            doc.write(value, e)?;
        }
    }
    Ok(())
}
