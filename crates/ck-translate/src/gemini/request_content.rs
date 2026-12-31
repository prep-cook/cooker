// The client side; the upstream side and the grammar both sides share are in
// `ck_provider::codec::gemini::request_content`.
use super::Table;
use super::request::names::json_names;
use super::request::{capture, preserve};
pub(crate) use ck_provider::codec::gemini::request_content::*;
use ck_provider::codec::{
    Error, Result,
    document::{Document, Name, Text, Value},
    media::{self, Encoding, Registry},
    source::Span,
};
use ck_stream::Writer;
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
};

pub(super) fn normalize(
    owner: &mut Writer,
    doc: &mut Document,
    message: usize,
    message_index: u64,
    calls: &mut Calls,
) -> Result<()> {
    super::object(doc, message)?;
    if let Some(role) = doc.member(message, "role")? {
        if doc.string_is(role, "model")? {
            doc.replace(role, Value::Text("assistant"))?;
        } else if !doc.string_is(role, "user")? && !doc.string_is(role, "system")? {
            return Err(Error::Schema);
        }
    } else {
        // A null role marks the absent one; a null source role is refused above.
        let absent = doc.add(Some(Name::Static("role")), Value::Null)?;
        preserve(owner, doc, message, absent, Some("role"))?;
        doc.set(message, "role", Value::Text("user"))?;
    }
    capture(owner, doc, message, &["role", "parts"], None)?;
    let parts = doc.remove(message, "parts")?.ok_or(Error::Schema)?;
    super::array(doc, parts)?;
    let content = doc.set(message, "content", Value::Array)?;
    let x = doc.required(doc.root(), "x_ck")?;
    let order = match doc.member(x, "gemini_order")? {
        Some(n) => n,
        None => doc.set(x, "gemini_order", Value::Array)?,
    };
    let order_entry = doc.add(None, Value::Object)?;
    doc.append(order, order_entry)?;
    doc.bind_origin(order_entry, message, Some("parts"))?;
    let order_parts = doc.set(order_entry, "parts", Value::Array)?;
    let mut index = 0;
    while let Some(part) = doc.node(parts)?.first {
        doc.detach(parts, part)?;
        super::object(doc, part)?;
        let entry = doc.add(None, Value::Object)?;
        doc.append(order_parts, entry)?;
        let place = Place {
            message,
            content,
            entry,
            message_index,
            index,
        };
        normalize_part(owner, doc, part, place, calls)?;
        doc.bind_origin(entry, part, Some("part"))?;
        index += 1;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Place {
    message: usize,
    content: usize,
    entry: usize,
    message_index: u64,
    index: u64,
}

const CANONICAL_PART: &[&str] = &[
    "type",
    "source",
    "mime",
    "timing",
    "protocol",
    "value",
    "id",
    "tool_call_id",
    "result",
    "arguments_format",
    "function",
];

fn normalize_part(owner: &mut Writer, doc: &mut Document, part: usize, place: Place, calls: &mut Calls) -> Result<()> {
    const PAYLOADS: [&str; 7] = [
        "text",
        "inlineData",
        "fileData",
        "functionCall",
        "functionResponse",
        "executableCode",
        "codeExecutionResult",
    ];
    json_names(doc, part, &PAYLOADS)?;
    json_names(doc, part, &["thoughtSignature", "videoMetadata"])?;
    let mut payloads = 0;
    for key in PAYLOADS {
        payloads += usize::from(doc.member(part, key)?.is_some());
    }
    if payloads > 1 {
        return Err(Error::Schema);
    }
    // Wire members named like canonical part members stay originals before normalization
    // writes those names.
    for &key in CANONICAL_PART {
        if let Some(n) = doc.remove(part, key)? {
            preserve(owner, doc, part, n, None)?;
        }
    }
    if let Some(signature) = doc.remove(part, "thoughtSignature")? {
        replay(doc, part, signature, place)?;
    }
    if let Some(call) = doc.remove(part, "functionCall")? {
        return tool_call(doc, part, call, place, calls);
    }
    if let Some(result) = doc.remove(part, "functionResponse")? {
        return tool_result(doc, part, result, place, calls);
    }
    doc.append(place.content, part)?;
    doc.set(place.entry, "kind", Value::Text("content"))?;
    if let Some(text) = doc.member(part, "text")? {
        super::string(doc, text)?;
        let reasoning = match doc.member(part, "thought")? {
            Some(n) => match doc.node(n)?.value {
                Value::Bool(b) => b,
                _ => return Err(Error::Schema),
            },
            None => false,
        };
        if let Some(n) = doc.remove(part, "thought")? {
            preserve(owner, doc, part, n, None)?;
        }
        doc.set(part, "type", Value::Text(if reasoning { "reasoning" } else { "text" }))?;
        capture(owner, doc, part, &["type", "text"], None)
    } else if let Some(data) = doc.remove(part, "inlineData")? {
        media_part(owner, doc, part, data, true)
    } else if let Some(data) = doc.remove(part, "fileData")? {
        media_part(owner, doc, part, data, false)
    } else if payloads == 0 && super::origin(doc, part, "signature")?.is_some() {
        doc.set(part, "type", Value::Text("reasoning"))?;
        doc.set(part, "text", Value::Text(""))?;
        doc.set(place.entry, "signature_only", Value::Bool(true))?;
        capture(owner, doc, part, &["type", "text"], None)
    } else {
        let value = doc.add(None, Value::Object)?;
        while let Some(n) = doc.node(part)?.first {
            doc.detach(part, n)?;
            doc.append(value, n)?;
        }
        doc.set(part, "type", Value::Text("opaque"))?;
        doc.set(part, "protocol", Value::Text("gemini"))?;
        doc.rename(value, "value")?;
        doc.append(part, value)
    }
}

fn replay(doc: &mut Document, part: usize, signature: usize, place: Place) -> Result<()> {
    super::string(doc, signature)?;
    let x = doc.required(doc.root(), "x_ck")?;
    let replay = doc.required(x, "replay")?;
    let binding = doc.add(None, Value::Object)?;
    doc.append(replay, binding)?;
    doc.set(binding, "message_index", Value::Unsigned(place.message_index))?;
    doc.set(binding, "block_index", Value::Unsigned(place.index))?;
    doc.set_id(
        binding,
        "item_id",
        media::local_id(b'i', doc.children(replay)?.count() as u64)?,
    )?;
    doc.set(binding, "kind", Value::Text("gemini"))?;
    doc.rename(signature, "signature")?;
    doc.append(binding, signature)?;
    let source = doc.set(binding, "source", Value::Object)?;
    doc.set(source, "protocol", Value::Text("gemini"))?;
    doc.bind_origin(binding, part, Some("signature"))
}

fn tool_call(doc: &mut Document, part: usize, call: usize, place: Place, turn: &mut Calls) -> Result<()> {
    let calls = match doc.member(place.message, "tool_calls")? {
        Some(n) => n,
        None => doc.set(place.message, "tool_calls", Value::Array)?,
    };
    doc.append(calls, part)?;
    doc.set(part, "type", Value::Text("function"))?;
    doc.set(part, "arguments_format", Value::Text("json"))?;
    let id = tool_id(doc, call, part, place.entry, "id")?;
    if id.is_none() {
        let id = place
            .message_index
            .checked_mul(1_000_000)
            .and_then(|n| n.checked_add(place.index))
            .ok_or(Error::Limit)?;
        doc.set_id(part, "id", media::local_id(b't', id)?)?;
    }
    if let Some(args) = doc.member(call, "args")? {
        doc.rename(args, "arguments")?;
    }
    turn.call(doc, place.message, part, doc.required(call, "name")?, id)?;
    doc.rename(call, "function")?;
    doc.append(part, call)?;
    doc.set(place.entry, "kind", Value::Text("call"))?;
    Ok(())
}

fn tool_result(doc: &mut Document, part: usize, result: usize, place: Place, calls: &mut Calls) -> Result<()> {
    doc.append(place.content, part)?;
    doc.set(part, "type", Value::Text("tool_result"))?;
    let name = doc.required(result, "name")?;
    let id = tool_id(doc, result, part, place.entry, "tool_call_id")?;
    calls.record(doc, part, name, id, true)?;
    doc.rename(result, "result")?;
    doc.append(part, result)?;
    doc.set(place.entry, "kind", Value::Text("result"))?;
    Ok(())
}

fn tool_id(
    doc: &mut Document,
    object: usize,
    part: usize,
    entry: usize,
    canonical: &'static str,
) -> Result<Option<usize>> {
    let wire_id = doc.remove(object, "id")?;
    let mut id = wire_id;
    for alias in ["call_id", "callId"] {
        if let Some(node) = doc.member(object, alias)? {
            super::string(doc, node)?;
            if let Some(previous) = id {
                if !doc.equal_strings(previous, node)? {
                    return Err(Error::Schema);
                }
            } else {
                id = Some(node);
            }
        }
    }
    if let Some(id) = wire_id {
        super::string(doc, id)?;
        doc.rename(id, canonical)?;
        doc.append(part, id)?;
        return Ok(Some(id));
    }
    // The aliases stay as supplied on native replay; only the canonical ID is new.
    doc.set(entry, "synthetic_id", Value::Bool(true))?;
    id.map(|id| doc.set(part, canonical, doc.node(id)?.value)).transpose()
}

pub(super) struct Calls {
    turn: Option<usize>,
    entries: Table<Tool>,
    hasher: RandomState,
}

#[derive(Clone, Copy)]
struct Tool {
    name_key: u64,
    id_key: u64,
    order: usize,
    part: usize,
    name: usize,
    id: Option<usize>,
    result: bool,
    taken: bool,
}

impl Calls {
    pub(super) fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            turn: None,
            entries: Table::new(owner)?,
            hasher: RandomState::new(),
        })
    }

    fn key(&self, doc: &Document, node: usize) -> Result<u64> {
        let mut hasher = self.hasher.build_hasher();
        let mut chars = doc.chars(node)?;
        while let Some(c) = chars.next_scalar()? {
            hasher.write_u32(u32::from(c));
        }
        Ok(hasher.finish())
    }

    fn call(&mut self, doc: &mut Document, message: usize, part: usize, name: usize, id: Option<usize>) -> Result<()> {
        if self.turn != Some(message) {
            self.resolve(doc)?;
            self.turn = Some(message);
        }
        self.record(doc, part, name, id, false)
    }

    fn record(&mut self, doc: &Document, part: usize, name: usize, id: Option<usize>, result: bool) -> Result<()> {
        self.entries.push(Tool {
            name_key: self.key(doc, name)?,
            id_key: id.map(|n| self.key(doc, n)).transpose()?.unwrap_or(0),
            order: self.entries.len(),
            part,
            name,
            id,
            result,
            taken: false,
        })?;
        Ok(())
    }

    pub(super) fn resolve(&mut self, doc: &mut Document) -> Result<()> {
        self.entries.sort_unstable_by_key(|t| t.name_key);
        let mut entries = &mut self.entries[..];
        while let Some(first) = entries.first() {
            let end = entries.partition_point(|t| t.name_key == first.name_key);
            let (mut run, rest) = entries.split_at_mut(end);
            while let Some(first) = run.first() {
                let name = first.name;
                let count = matching(run, |t| doc.equal_strings(t.name, name))?;
                let (group, rest) = run.split_at_mut(count);
                pair_name(doc, group)?;
                run = rest;
            }
            entries = rest;
        }
        while let Some(last) = self.entries.len().checked_sub(1) {
            self.entries.swap_remove(last);
        }
        Ok(())
    }
}

// Hashes narrow the search; only equal strings belong to the same group.
fn matching(entries: &mut [Tool], mut equal: impl FnMut(&Tool) -> Result<bool>) -> Result<usize> {
    let mut count = 0;
    for i in 0..entries.len() {
        if equal(&entries[i])? {
            entries.swap(count, i);
            count += 1;
        }
    }
    Ok(count)
}

fn pair_name(doc: &mut Document, entries: &mut [Tool]) -> Result<()> {
    entries.sort_unstable_by_key(|t| (t.id.is_none(), t.id_key));
    let end = entries.partition_point(|t| t.id.is_some());
    let mut explicit = &mut entries[..end];
    while let Some(first) = explicit.first() {
        let end = explicit.partition_point(|t| t.id_key == first.id_key);
        let (mut run, rest) = explicit.split_at_mut(end);
        while let Some(first) = run.first() {
            let id = first.id.ok_or(Error::Schema)?;
            let count = matching(run, |t| doc.equal_strings(t.id.ok_or(Error::Schema)?, id))?;
            let (group, rest) = run.split_at_mut(count);
            pair_exact(group);
            run = rest;
        }
        explicit = rest;
    }
    entries.sort_unstable_by_key(|t| (t.taken, t.result, t.id.is_some(), t.order));
    let end = entries.partition_point(|t| !t.taken);
    let entries = &entries[..end];
    let (calls, results) = entries.split_at(entries.partition_point(|t| !t.result));
    pair_remaining(doc, calls, results)
}

fn pair_exact(group: &mut [Tool]) {
    group.sort_unstable_by_key(|t| (t.result, t.order));
    let (calls, results) = group.split_at_mut(group.partition_point(|t| !t.result));
    let mut calls = calls.iter_mut().peekable();
    for (index, result) in results.iter_mut().enumerate() {
        if calls.peek().is_some_and(|call| call.order < result.order) {
            if let Some(call) = calls.next() {
                call.taken = true;
            }
            result.taken = true;
        } else if index != 0 {
            // A repeated ID cannot claim another ID-less call.
            result.taken = true;
        }
    }
}

fn pair_remaining(doc: &mut Document, calls: &[Tool], results: &[Tool]) -> Result<()> {
    let (mut calls, mut explicit_calls) = calls.split_at(calls.partition_point(|t| t.id.is_none()));
    let (mut results, mut explicit_results) = results.split_at(results.partition_point(|t| t.id.is_none()));
    while let Some(call) = earlier(calls.first(), explicit_calls.first()) {
        if results.first().is_some_and(|result| result.order < call.order) {
            return Err(Error::Schema);
        }
        explicit_results = &explicit_results[explicit_results.partition_point(|result| result.order < call.order)..];
        let result = if call.id.is_some() {
            explicit_calls = &explicit_calls[1..];
            results.split_off_first()
        } else {
            // An explicit result may stand alone. A result without an ID needs a call.
            let needed = results.len().saturating_sub(explicit_calls.len());
            let spare = calls.len().saturating_sub(needed);
            let explicit = explicit_results.first().filter(|_| spare > 0);
            // Reserve enough calls and results for the remaining explicit IDs before pairing two missing IDs.
            let can_pair = calls.len() > spare.min(explicit_results.len()) && needed > 0;
            calls = &calls[1..];
            match earlier(results.first().filter(|_| can_pair), explicit) {
                Some(t) if t.id.is_some() => explicit_results.split_off_first(),
                Some(_) => results.split_off_first(),
                None => None,
            }
        };
        if let Some(result) = result {
            if let Some(id) = result.id {
                doc.replace(doc.required(call.part, "id")?, doc.node(id)?.value)?;
            } else {
                let id = doc.node(doc.required(call.part, "id")?)?.value;
                doc.set(result.part, "tool_call_id", id)?;
            }
        }
    }
    if !results.is_empty() {
        return Err(Error::Schema);
    }
    Ok(())
}

fn earlier<'a>(a: Option<&'a Tool>, b: Option<&'a Tool>) -> Option<&'a Tool> {
    match (a, b) {
        (Some(a), Some(b)) if a.order < b.order => Some(a),
        (_, Some(b)) => Some(b),
        (a, None) => a,
    }
}

fn media_part(owner: &mut Writer, doc: &mut Document, part: usize, data: usize, inline: bool) -> Result<()> {
    json_names(doc, data, &["mimeType", "fileUri"])?;
    let mime = doc.member(data, "mimeType")?;
    let kind = if let Some(mime) = mime {
        modality(doc, mime)?
    } else {
        "document"
    };
    doc.set(part, "type", Value::Text(kind))?;
    if let Some(mime) = doc.remove(data, "mimeType")? {
        doc.rename(mime, "mime")?;
        doc.append(part, mime)?;
    }
    let payload = doc
        .remove(data, if inline { "data" } else { "fileUri" })?
        .ok_or(Error::Schema)?;
    // Inline data streamed during ingress is already a media reference; `register` checks
    // that every other inline payload is a string.
    if !inline {
        super::string(doc, payload)?;
    }
    let source = doc.set(part, "source", Value::Object)?;
    doc.set(source, "kind", Value::Text(if inline { "data" } else { "uri" }))?;
    doc.rename(payload, if inline { "ref" } else { "uri" })?;
    doc.append(source, payload)?;
    while let Some(n) = doc.node(data)?.first {
        doc.detach(data, n)?;
        preserve(owner, doc, source, n, None)?;
    }
    timing(doc, part)?;
    capture(owner, doc, part, &["type", "source", "mime", "timing"], None)
}

fn timing(doc: &mut Document, part: usize) -> Result<()> {
    let Some(metadata) = doc.member(part, "videoMetadata")? else {
        return Ok(());
    };
    if !matches!(doc.node(metadata)?.value, Value::Object) {
        return Ok(());
    }
    json_names(doc, metadata, &["startOffset", "endOffset"])?;
    let start = match doc.member(metadata, "startOffset")? {
        Some(n) => seconds(doc, n)?,
        None => None,
    };
    let Some(start) = start else {
        return Ok(());
    };
    let end = match doc.member(metadata, "endOffset")? {
        Some(n) => seconds(doc, n)?,
        None => None,
    };
    let timing = doc.set(part, "timing", Value::Object)?;
    doc.set(timing, "start", start)?;
    if let Some(end) = end {
        doc.set(timing, "end", end)?;
    }
    doc.set(timing, "unit", Value::Text("seconds"))?;
    Ok(())
}

fn seconds(doc: &Document, node: usize) -> Result<Option<Value>> {
    let Value::String(text) = doc.node(node)?.value else {
        return Ok(None);
    };
    let mut buffer = [0u8; 32];
    let mut length = 0;
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        if !c.is_ascii() || length == buffer.len() {
            return Ok(None);
        }
        buffer[length] = c as u8;
        length += 1;
    }
    let Some((b's', number)) = buffer[..length].split_last() else {
        return Ok(None);
    };
    let (whole, fraction) = match number.iter().position(|&b| b == b'.') {
        Some(dot) => (&number[..dot], Some(&number[dot + 1..])),
        None => (number, None),
    };
    let digits = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    if !digits(whole)
        || (whole.len() > 1 && whole[0] == b'0')
        || fraction.is_some_and(|f| !digits(f))
        || text.span.end - text.span.start != length as u64 + 2
    {
        return Ok(None);
    }
    Ok(Some(Value::Number(Text {
        source: text.source,
        span: Span {
            start: text.span.start + 1,
            end: text.span.end - 2,
        },
    })))
}

pub(super) fn register(doc: &mut Document, media: &mut Registry) -> Result<()> {
    let messages = doc.required(doc.root(), "messages")?;
    let mut message = doc.node(messages)?.first;
    while let Some(m) = message {
        message = doc.node(m)?.next;
        let parts = doc.required(m, "content")?;
        let mut next = doc.node(parts)?.first;
        while let Some(part) = next {
            next = doc.node(part)?.next;
            if let Some(source) = doc.member(part, "source")?
                && super::is(doc, source, "kind", "data")?
            {
                let node = doc.required(source, "ref")?;
                if media.get(doc, node)?.is_some() {
                    continue;
                }
                let Value::String(data) = doc.node(node)?.value else {
                    return Err(Error::Schema);
                };
                let mime = doc.member(part, "mime")?;
                let kind = mime.map(|n| modality(doc, n)).transpose()?.unwrap_or("document");
                media.register(doc, node, data, Encoding::Base64AnyAlphabet, kind, mime)?;
            }
        }
    }
    Ok(())
}
