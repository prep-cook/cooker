use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode,
    encode::Encoder,
    provenance::{isolated_list, leaf, pointer, write_segment},
};
use ck_stream::Writer;

use super::provenance;

fn list(doc: &mut Document, key: &'static str) -> Result<usize> {
    let x = doc.required(doc.root(), "x_ck")?;
    match doc.member(x, key)? {
        Some(n) => Ok(n),
        None => doc.set(x, key, Value::Array),
    }
}

fn entry(doc: &mut Document, owner: &mut Writer, field: usize, list: usize, value_key: &'static str) -> Result<usize> {
    let parent = doc.node(field)?.parent.ok_or(Error::Schema)?;
    let lease = encode::scratch(owner, |e| pointer(doc, field, e))?;
    let pointer = doc.import_json(owner, lease)?;
    let entry = doc.add(None, Value::Object)?;
    doc.append(list, entry)?;
    doc.bind_origin(entry, parent, None)?;
    doc.rename(pointer, "pointer")?;
    doc.append(entry, pointer)?;
    doc.detach(parent, field)?;
    doc.rename(field, value_key)?;
    doc.append(entry, field)?;
    Ok(entry)
}

pub fn cache(doc: &mut Document, owner: &mut Writer, parent: usize) -> Result<()> {
    if let Some(value) = doc.member(parent, "cache_control")? {
        capture_cache(doc, owner, value)?;
    }
    Ok(())
}

pub fn message(doc: &mut Document, owner: &mut Writer, message: usize, index: u64) -> Result<()> {
    cache(doc, owner, message)?;
    if let Some(content) = doc.member(message, "content")?
        && matches!(doc.node(content)?.value, Value::Array)
    {
        let mut next = doc.node(content)?.first;
        while let Some(part) = next {
            next = doc.node(part)?.next;
            cache(doc, owner, part)?;
        }
    }
    if let Some(calls) = doc.member(message, "tool_calls")? {
        let mut next = doc.node(calls)?.first;
        let mut block = 0;
        while let Some(call) = next {
            next = doc.node(call)?.next;
            signatures(doc, owner, call, call, index, block)?;
            for carrier in ["function", "custom"] {
                if let Some(function) = doc.member(call, carrier)? {
                    signatures(doc, owner, function, call, index, block)?;
                }
            }
            block += 1;
        }
    }
    Ok(())
}

fn signatures(
    doc: &mut Document,
    owner: &mut Writer,
    parent: usize,
    call: usize,
    message: u64,
    block: u64,
) -> Result<()> {
    for key in ["thoughtSignature", "thought_signature"] {
        if let Some(value) = doc.member(parent, key)? {
            signature(doc, owner, value, call, message, block)?;
        }
    }
    if let Some(extra) = doc.member(parent, "extra_content")?
        && matches!(doc.node(extra)?.value, Value::Object)
        && let Some(google) = doc.member(extra, "google")?
        && matches!(doc.node(google)?.value, Value::Object)
        && let Some(value) = doc.member(google, "thought_signature")?
    {
        signature(doc, owner, value, call, message, block)?;
    }
    Ok(())
}

fn signature(
    doc: &mut Document,
    owner: &mut Writer,
    value: usize,
    call: usize,
    message: u64,
    block: u64,
) -> Result<()> {
    super::request::require_string(doc, value)?;
    let id = doc.required(call, "id")?;
    let id_value = doc.node(id)?.value;
    let replay = list(doc, "replay")?;
    let entry = entry(doc, owner, value, replay, "signature")?;
    doc.set(entry, "message_index", Value::Unsigned(message))?;
    doc.set(entry, "block_index", Value::Unsigned(block))?;
    doc.set(entry, "item_id", id_value)?;
    doc.set(entry, "kind", Value::Text("signature"))?;
    doc.set(entry, "source", Value::Text("gemini"))?;
    Ok(())
}

pub fn declarations(doc: &mut Document, owner: &mut Writer) -> Result<()> {
    let root = doc.root();
    let Some(tools) = doc.member(root, "tools")? else {
        return Ok(());
    };
    if matches!(doc.node(tools)?.value, Value::Null) {
        return Ok(());
    }
    let mut next = doc.node(tools)?.first;
    while let Some(tool) = next {
        next = doc.node(tool)?.next;
        cache(doc, owner, tool)?;
        let kind = doc.required(tool, "type")?;
        for key in ["function", "custom"] {
            if let Some(declaration) = doc.member(tool, key)? {
                cache(doc, owner, declaration)?;
            }
        }
        if doc.string_is(kind, "custom")? {
            let declaration = doc.required(tool, "custom")?;
            let lease = encode::scratch(owner, |e| pointer(doc, tool, e))?;
            let pointer = doc.import_json(owner, lease)?;
            let tools = list(doc, "tools")?;
            let item = doc.add(None, Value::Object)?;
            doc.append(tools, item)?;
            doc.bind_origin(item, tool, None)?;
            doc.rename(pointer, "pointer")?;
            doc.append(item, pointer)?;
            // The projection shares mapped scalar storage, not a serialized body copy.
            let projection = doc.clone_tree(declaration)?;
            doc.rename(projection, "declaration")?;
            doc.append(item, projection)?;
            doc.set(item, "arguments_format", Value::Text("text"))?;
            if let Some(namespace) = doc.member(declaration, "namespace")? {
                let namespace = doc.clone_tree(namespace)?;
                doc.append(item, namespace)?;
            }
        }
    }
    Ok(())
}

pub(super) fn destination(doc: &Document) -> Result<()> {
    let x = doc.required(doc.root(), "x_ck")?;
    if let Some(session) = doc.member(x, "session")?
        && doc.node(session)?.first.is_some()
    {
        return Err(Error::Unsupported);
    }
    if let Some(parameters) = doc.member(x, "provider_parameters")? {
        check_parameters(doc, parameters)?;
    }
    // A foreign signature is left out of the history; a compaction item is the history.
    if let Some(replay) = doc.member(x, "replay")? {
        for entry in doc.children(replay)? {
            let live = match doc.origin(entry)? {
                Some((parent, _)) => crate::codec::provenance::attached(doc, parent)?,
                None => true,
            };
            if live && crate::codec::provenance::compaction(doc, entry)? {
                return Err(Error::Unsupported);
            }
        }
    }
    if super::request::json_schema::from_gemini(doc)?
        && let Some(tools) = doc.member(doc.root(), "tools")?
        && matches!(doc.node(tools)?.value, Value::Array)
    {
        for tool in doc.children(tools)? {
            super::request::json_schema::check_function(doc, doc.required(tool, "function")?, false)?;
        }
    }
    Ok(())
}

/// Refuses another protocol's settings that hold content or ask for another kind of answer.
/// Every other one is a hint, which stays behind.
fn check_parameters(doc: &Document, parameters: usize) -> Result<()> {
    for native in doc.children(parameters)? {
        for key in ["conversation", "container", "cachedContent"] {
            if let Some(value) = doc.member(native, key)?
                && !matches!(doc.node(value)?.value, Value::Null)
            {
                return Err(Error::Unsupported);
            }
        }
        // Ingress leaves a calling mode here that it cannot map. `VALIDATED` alone is Chat's
        // default; any other one, or a list of names, limits what the model may call.
        if let Some(config) = doc.member(native, "toolConfig")?
            && matches!(doc.node(config)?.value, Value::Object)
        {
            for key in ["functionCallingConfig", "function_calling_config"] {
                if let Some(calling) = doc.member(config, key)?
                    && matches!(doc.node(calling)?.value, Value::Object)
                {
                    super::request_schema::only(doc, calling, &["mode"])?;
                    if let Some(mode) = doc.member(calling, "mode")?
                        && !doc.string_is(mode, "VALIDATED")?
                    {
                        return Err(Error::Unsupported);
                    }
                }
            }
        }
        if let Some(config) = doc.member(native, "generationConfig")?
            && matches!(doc.node(config)?.value, Value::Object)
        {
            for key in ["responseModalities", "speechConfig", "imageConfig", "candidateCount"] {
                if doc.member(config, key)?.is_some() {
                    return Err(Error::Unsupported);
                }
            }
        }
    }
    Ok(())
}

/// Whether the request came from Chat ingress.
pub(super) fn from_chat(doc: &Document) -> Result<bool> {
    original_protocol_is(doc, "chat")
}

fn original_protocol_is(doc: &Document, protocol: &str) -> Result<bool> {
    let x = doc.required(doc.root(), "x_ck")?;
    match doc.member(x, "original_protocol")? {
        Some(original) => doc.string_is(original, protocol),
        None => Ok(false),
    }
}

pub(super) fn members(doc: &Document, parent: usize, first: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if !from_chat(doc)? {
        return Ok(());
    }
    let replay = doc.member(doc.required(doc.root(), "x_ck")?, "replay")?;
    for entry in doc.origins(parent)? {
        if replay != doc.node(entry)?.parent {
            continue;
        }
        let Some(value) = doc.member(entry, "signature")? else {
            continue;
        };
        let pointer = doc.required(entry, "pointer")?;
        let name = leaf(doc.chars(pointer)?)?;
        let mut exists = false;
        for child in doc.children(parent)? {
            exists |= name.matches(doc, doc.node(child)?.name.ok_or(Error::Schema)?)?;
        }
        if exists {
            continue;
        }
        if !*first {
            e.bytes(b",")?;
        }
        *first = false;
        write_segment(name, e)?;
        e.bytes(b":")?;
        write(doc, value, e)?;
    }
    Ok(())
}

pub(super) fn write(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let value = doc.node(node)?;
    if !matches!(value.value, Value::Object | Value::Array) {
        return doc.write(node, e);
    }
    let object = matches!(value.value, Value::Object);
    e.bytes(if object { b"{" } else { b"[" })?;
    let mut first = true;
    for child in doc.children(node)? {
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        if object {
            doc.write_name(doc.node(child)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
        }
        write(doc, child, e)?;
    }
    if object {
        members(doc, node, &mut first, e)?;
        provenance::request_members_first(doc, node, None, &[], &[], &mut first, e)?;
    }
    e.bytes(if object { b"}" } else { b"]" })
}

pub(super) fn capture_cache(doc: &mut Document, owner: &mut Writer, value: usize) -> Result<usize> {
    if !matches!(doc.node(value)?.value, Value::Object | Value::Null) {
        return Err(Error::Schema);
    }
    // `cache_control` is Anthropic's member: it goes to the Anthropic isolated map, which only
    // Anthropic request egress reads (owner ruling Q3, 2026-11-16).
    let list = isolated_list(doc, "anthropic", "cache_control")?;
    entry(doc, owner, value, list, "value")
}
