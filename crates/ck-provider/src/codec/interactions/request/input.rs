use super::{
    Ctx, Source, blank,
    calls::{function_call, result_part, tool_message},
    empty, quoted, str_is, string_like, text,
};
use crate::boundary::is;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
    gemini::{ReplaySignature, reasoning_signature, replay_signature},
};
use crate::gostr::GoStr;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Text,
    Reasoning,
    Media,
    Result,
    /// A Chat part the ingress left opaque that the Chat pair still converted.
    Opaque,
    /// An attachment Interactions cannot carry: a provider file id, or no payload.
    Unsendable,
    Skip,
}

pub(super) fn part_kind(doc: &Document, part: usize) -> Result<Part> {
    let Some(kind) = doc.member(part, "type")? else {
        return Ok(Part::Skip);
    };
    Ok(if str_is(doc, kind, "text")? {
        Part::Text
    } else if str_is(doc, kind, "reasoning")? {
        Part::Reasoning
    } else if str_is(doc, kind, "tool_result")? {
        Part::Result
    } else if ["image", "audio", "video", "document"]
        .iter()
        .try_fold(false, |yes, k| Ok::<_, Error>(yes || str_is(doc, kind, k)?))?
    {
        let sendable = match doc.member(part, "source")? {
            Some(source) if is(doc, source, "kind", "data")? => true,
            Some(source) if is(doc, source, "kind", "uri")? => doc
                .member(source, "uri")?
                .is_some_and(|u| !blank(doc, u).unwrap_or(true)),
            _ => false,
        };
        if sendable { Part::Media } else { Part::Unsendable }
    } else if str_is(doc, kind, "opaque")? {
        opaque_kind(doc, part)?
    } else {
        Part::Skip
    })
}

/// An opaque part: a Chat file or document with inline data and a type the Chat pair converted
/// (`normalizeOpenAIFileData`); an attachment of the Claude or Chat pairs' dropped kinds is
/// unsendable.
fn opaque_kind(doc: &Document, part: usize) -> Result<Part> {
    let Some(value) = doc.member(part, "value")? else {
        return Ok(Part::Skip);
    };
    let Some(kind) = doc.member(value, "type")? else {
        return Ok(Part::Skip);
    };
    let kind = text(doc, kind).unwrap_or_default().trim().go_lower();
    if is(doc, part, "protocol", "chat")? && matches!(kind.as_str(), "document" | "file" | "input_file") {
        return Ok(if opaque_file(doc, value)?.is_some() {
            Part::Opaque
        } else {
            Part::Unsendable
        });
    }
    Ok(match kind.as_str() {
        "image" | "document" | "container_upload" | "file" | "input_file" | "input_audio" | "audio" => Part::Unsendable,
        _ => Part::Skip,
    })
}

/// The `(mime_type, data)` of an opaque Chat file: `file.file_data`, `file_data` or `data`, as
/// a base64 data URL or beside a `mime_type`.
fn opaque_file(doc: &Document, value: usize) -> Result<Option<(String, String)>> {
    let file = doc.member(value, "file")?;
    let first = |names: &[&str]| -> Result<String> {
        for &name in names {
            for parent in [file, Some(value)].into_iter().flatten() {
                if let Some(n) = doc.member(parent, name)?
                    && string_like(doc, n)?
                {
                    let s = text(doc, n)?;
                    if !s.trim().is_empty() {
                        return Ok(s);
                    }
                }
            }
        }
        Ok(String::new())
    };
    let data = first(&["file_data", "data"])?;
    if data.is_empty() {
        return Ok(None);
    }
    let mime = first(&["mime_type", "mimeType"])?;
    if let Some(rest) = data
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .map(|_| &data[5..])
    {
        let Some((meta, payload)) = rest.split_once(',') else {
            return Ok(None);
        };
        let mut fields = meta.split(';');
        let mime = fields.next().unwrap_or_default().trim();
        let base64 = fields.any(|f| f.trim().eq_ignore_ascii_case("base64"));
        return Ok((base64 && !mime.is_empty() && !payload.is_empty()).then(|| (mime.to_owned(), payload.to_owned())));
    }
    Ok((!mime.is_empty()).then_some((mime, data)))
}

/// An opaque Chat file as a document part.
fn opaque(ctx: &Ctx<'_>, part: usize, kind: &str, steps: &mut Steps, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let value = doc.required(part, "value")?;
    let Some((mime, data)) = opaque_file(doc, value)? else {
        return Ok(());
    };
    steps.part(kind, ctx.src == Source::Gemini, e)?;
    e.bytes(b"{\"type\":\"document\"")?;
    let file = doc.member(value, "file")?;
    for parent in [file, Some(value)].into_iter().flatten() {
        if let Some(name) = doc.member(parent, "filename")?
            && string_like(doc, name)?
            && !blank(doc, name)?
        {
            e.bytes(b",\"filename\":")?;
            doc.write(name, e)?;
            break;
        }
    }
    e.bytes(b",\"mime_type\":")?;
    e.string(&mime)?;
    e.bytes(b",\"data\":")?;
    e.string(&data)?;
    e.bytes(b"}")
}

/// The `input` array: steps in message order. Consecutive content parts of a turn share one
/// `user_input` or `model_output` step; thinking, calls and results are steps of their own.
struct Steps {
    first: bool,
    open: bool,
    first_part: bool,
    needs_call_signature: bool,
}

impl Steps {
    fn begin(&mut self, e: &mut Encoder<'_, '_>) -> Result<()> {
        self.close(e)?;
        if !self.first {
            e.bytes(b",")?;
        }
        self.first = false;
        Ok(())
    }

    /// Opens a content step of `kind` unless one is open, then separates the next part. The
    /// Gemini pair gives every part a step of its own (`single`).
    fn part(&mut self, kind: &str, single: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
        if single {
            self.close(e)?;
        }
        if !self.open {
            self.begin(e)?;
            e.bytes(b"{\"type\":")?;
            e.string(kind)?;
            e.bytes(b",\"content\":[")?;
            self.open = true;
            self.first_part = true;
        }
        if !self.first_part {
            e.bytes(b",")?;
        }
        self.first_part = false;
        Ok(())
    }

    fn close(&mut self, e: &mut Encoder<'_, '_>) -> Result<()> {
        if self.open {
            e.bytes(b"]}")?;
            self.open = false;
        }
        Ok(())
    }
}

pub(super) fn input(ctx: &Ctx<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let messages = doc.required(doc.root(), "messages")?;
    let fill_missing = ctx.gemini_upstream && matches!(ctx.src, Source::Chat | Source::Anthropic);
    let mut steps = Steps {
        first: true,
        open: false,
        first_part: false,
        needs_call_signature: fill_missing,
    };
    for message in doc.children(messages)? {
        let role = doc.required(message, "role")?;
        if str_is(doc, role, "system")? || str_is(doc, role, "developer")? {
            continue;
        }
        if str_is(doc, role, "assistant")? {
            assistant(ctx, message, &mut steps, e)?;
        } else if str_is(doc, role, "tool")? || str_is(doc, role, "function")? {
            steps.begin(e)?;
            tool_message(ctx, message, e)?;
            steps.needs_call_signature = fill_missing;
        } else {
            user(ctx, message, &mut steps, e)?;
            steps.needs_call_signature = fill_missing;
        }
        steps.close(e)?;
    }
    Ok(())
}

fn assistant(ctx: &Ctx<'_>, message: usize, steps: &mut Steps, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    if let Some(reasoning) = doc.member(message, "reasoning_content")? {
        if string_like(doc, reasoning)? {
            if !empty(doc, reasoning)? {
                steps.begin(e)?;
                thought(doc, None, &[reasoning], e)?;
            }
        } else if matches!(doc.node(reasoning)?.value, Value::Array) {
            for item in doc.children(reasoning)? {
                let text = match doc.member(item, "text")? {
                    Some(t) if string_like(doc, t)? && !blank(doc, t)? => Some(t),
                    _ => doc.member(item, "content")?,
                };
                if let Some(text) = text.filter(|&t| string_like(doc, t).unwrap_or(false))
                    && !blank(doc, text)?
                {
                    steps.begin(e)?;
                    thought(doc, None, &[text], e)?;
                }
            }
        }
    }
    if gemini_turn(ctx, message, "model_output", steps, e)? {
        return Ok(());
    }
    if let Some(signature) = reasoning_signature(doc, message)? {
        return reasoning_item(ctx, message, signature, steps, e);
    }
    if let Some(content) = doc.member(message, "content")? {
        content_steps(ctx, content, "model_output", steps, e)?;
    }
    if let Some(calls) = doc.member(message, "tool_calls")?
        && matches!(doc.node(calls)?.value, Value::Array)
    {
        for call in doc.children(calls)? {
            call_step(ctx, call, steps, e)?;
        }
    }
    Ok(())
}

/// A reasoning item a Responses client replays with its Gemini signature: one thought step, as
/// the upstream sent it.
fn reasoning_item(
    ctx: &Ctx<'_>,
    message: usize,
    signature: usize,
    steps: &mut Steps,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = ctx.doc;
    let mut texts = Vec::new();
    for part in doc.children(doc.required(message, "content")?)? {
        if let Some(text) = doc.member(part, "text")?
            && !empty(doc, text)?
        {
            texts.push(text);
        }
    }
    steps.begin(e)?;
    thought(doc, Some(ReplaySignature::Supplied(signature)), &texts, e)
}

fn user(ctx: &Ctx<'_>, message: usize, steps: &mut Steps, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    if gemini_turn(ctx, message, "user_input", steps, e)? {
        return Ok(());
    }
    if let Some(content) = doc.member(message, "content")? {
        content_steps(ctx, content, "user_input", steps, e)?;
    }
    Ok(())
}

/// A Gemini client's turn in its native part order (the ingress records it beside the Chat
/// split of content and calls). False when the turn has no recorded order.
fn gemini_turn(ctx: &Ctx<'_>, message: usize, kind: &str, steps: &mut Steps, e: &mut Encoder<'_, '_>) -> Result<bool> {
    let doc = ctx.doc;
    if ctx.src != Source::Gemini {
        return Ok(false);
    }
    let Some(order) = crate::codec::gemini::origin(doc, message, "parts")? else {
        return Ok(false);
    };
    let content = doc.member(message, "content")?;
    let calls = doc.member(message, "tool_calls")?;
    for entry in doc.children(doc.required(order, "parts")?)? {
        let Some((node, _)) = doc.origin(entry)? else {
            continue;
        };
        let parent = doc.node(node)?.parent;
        if parent.is_some() && parent == calls {
            call_step(ctx, node, steps, e)?;
        } else if parent.is_some() && parent == content {
            content_part(ctx, message, node, kind, steps, e)?;
        }
    }
    Ok(true)
}

/// A history call: its Gemini signature as a thought step first, then the `function_call` step.
fn call_step(ctx: &Ctx<'_>, call: usize, steps: &mut Steps, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    if let Some(kind) = doc.member(call, "type")?
        && !empty(doc, kind)?
        && !(str_is(doc, kind, "function")? || ctx.responses && str_is(doc, kind, "custom")?)
    {
        return Ok(());
    }
    let Some(function) = doc.member(call, "function")? else {
        return Ok(());
    };
    let fill_missing = std::mem::take(&mut steps.needs_call_signature);
    if let Some(signature) = signature(doc, call, fill_missing)? {
        steps.begin(e)?;
        thought(doc, Some(signature), &[], e)?;
    }
    steps.begin(e)?;
    function_call(ctx, call, function, e)
}

/// The steps of one turn's content. A string is one text part (a Chat client's empty string
/// sends nothing); in an array, thinking flushes the open step and becomes a `thought` step,
/// a tool result a `function_result` step, and the other parts join the open step.
fn content_steps(ctx: &Ctx<'_>, content: usize, kind: &str, steps: &mut Steps, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    if string_like(doc, content)? {
        if ctx.src == Source::Chat && empty(doc, content)? {
            return Ok(());
        }
        steps.part(kind, ctx.src == Source::Gemini, e)?;
        e.bytes(b"{\"type\":\"text\",\"text\":")?;
        quoted(doc, content, e)?;
        return e.bytes(b"}");
    }
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(());
    }
    let message = doc.node(content)?.parent.ok_or(Error::Schema)?;
    for part in aligned(ctx, message, content)? {
        content_part(ctx, message, part, kind, steps, e)?;
    }
    Ok(())
}

/// One content part of a turn (see [`content_steps`]).
fn content_part(
    ctx: &Ctx<'_>,
    message: usize,
    part: usize,
    kind: &str,
    steps: &mut Steps,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = ctx.doc;
    if ctx.gemini_upstream && ctx.src == Source::Anthropic && crate::codec::gemini::request_search::result(doc, part)? {
        return Ok(());
    }
    match part_kind(doc, part)? {
        Part::Text => {
            let text = doc.required(part, "text")?;
            // The Claude and Gemini pairs leave out an empty text part (its signature stays as
            // a thought); Chat keeps it.
            if ctx.src != Source::Chat && empty(doc, text)? {
                if let Some(signature) = signature(doc, part, false)? {
                    steps.begin(e)?;
                    thought(doc, Some(signature), &[], e)?;
                }
                return Ok(());
            }
            steps.part(kind, ctx.src == Source::Gemini, e)?;
            e.bytes(b"{\"type\":\"text\",\"text\":")?;
            quoted(doc, text, e)?;
            e.bytes(b"}")
        }
        Part::Reasoning => {
            let mut text = doc.member(part, "text")?;
            if let Some(t) = text
                && empty(doc, t)?
            {
                text = None;
            }
            let signature = signature(doc, part, false)?;
            if text.is_none() && signature.is_none() {
                return Ok(());
            }
            steps.begin(e)?;
            thought(doc, signature, text.as_slice(), e)
        }
        Part::Media => {
            steps.part(kind, ctx.src == Source::Gemini, e)?;
            media(ctx, part, e)
        }
        Part::Result => {
            steps.begin(e)?;
            result_part(ctx, message, part, e)
        }
        Part::Opaque => opaque(ctx, part, kind, steps, e),
        Part::Unsendable | Part::Skip => Ok(()),
    }
}

/// The parts of `content` in the order the pairs sent them: a Claude user turn's tool results
/// follow the order of the calls in the turn before (`alignClaudeToolResults`), when every call
/// has exactly one result.
fn aligned(ctx: &Ctx<'_>, message: usize, content: usize) -> Result<Vec<usize>> {
    let doc = ctx.doc;
    let parts: Vec<usize> = doc.children(content)?.collect();
    if ctx.src != Source::Anthropic || !is(doc, message, "role", "user")? {
        return Ok(parts);
    }
    let previous = ctx.history.previous(message);
    let Some(calls) = previous.map(|p| doc.member(p, "tool_calls")).transpose()?.flatten() else {
        return Ok(parts);
    };
    let ids: Vec<usize> = doc
        .children(calls)?
        .filter_map(|call| doc.member(call, "id").ok().flatten())
        .collect();
    let slots: Vec<usize> = (0..parts.len())
        .filter(|&i| part_kind(doc, parts[i]).is_ok_and(|k| k == Part::Result))
        .collect();
    if ids.is_empty() || slots.len() != ids.len() {
        return Ok(parts);
    }
    // The slots that answer each id, in their order, so that every call takes the first left.
    let mut answers = HashMap::<String, VecDeque<usize>>::new();
    for &slot in &slots {
        if let Some(answer) = doc.member(parts[slot], "tool_call_id")? {
            answers.entry(text(doc, answer)?).or_default().push_back(slot);
        }
    }
    let mut order = Vec::with_capacity(slots.len());
    for &id in &ids {
        if empty(doc, id)? {
            return Ok(parts);
        }
        let Some(slot) = answers.get_mut(&text(doc, id)?).and_then(VecDeque::pop_front) else {
            return Ok(parts);
        };
        order.push(slot);
    }
    let mut out = parts.clone();
    for (slot, from) in slots.iter().zip(order) {
        out[*slot] = parts[from];
    }
    Ok(out)
}

/// The thought signature bound to a part or call.
fn signature(doc: &Document, node: usize, fill_missing: bool) -> Result<Option<ReplaySignature>> {
    match replay_signature(doc, node, None, fill_missing)? {
        Some(ReplaySignature::Supplied(signature)) if !string_like(doc, signature)? || blank(doc, signature)? => {
            Ok(None)
        }
        signature => Ok(signature),
    }
}

/// `{"type":"thought","signature":...,"content":[{"type":"text","text":...}]}`, without the
/// member it has no value for.
fn thought(doc: &Document, signature: Option<ReplaySignature>, texts: &[usize], e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"type\":\"thought\"")?;
    if let Some(signature) = signature {
        e.bytes(b",\"signature\":")?;
        signature.write(doc, e)?;
    }
    for (i, &text) in texts.iter().enumerate() {
        e.bytes(if i == 0 { b",\"content\":[" } else { b"," })?;
        e.bytes(b"{\"type\":\"text\",\"text\":")?;
        quoted(doc, text, e)?;
        e.bytes(b"}")?;
    }
    e.bytes(if texts.is_empty() { b"}" } else { b"]}" })
}

/// A media part: inline data as `data` with its `mime_type`; a URI as `uri` (a Chat client's
/// pair names an image URL `image_url` and a file URL `file_url`).
pub(super) fn media(ctx: &Ctx<'_>, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let kind = doc.required(part, "type")?;
    let source = doc.required(part, "source")?;
    e.bytes(b"{\"type\":")?;
    doc.write(kind, e)?;
    if let Some(filename) = doc.member(part, "filename")?
        && !empty(doc, filename)?
    {
        e.bytes(b",\"filename\":")?;
        doc.write(filename, e)?;
    }
    if let Some(mime) = doc.member(part, "mime")?
        && !empty(doc, mime)?
    {
        e.bytes(b",\"mime_type\":")?;
        doc.write(mime, e)?;
    }
    if is(doc, source, "kind", "data")? {
        e.bytes(b",\"data\":")?;
        ctx.view.media.write_base64(doc, doc.required(source, "ref")?, e)?;
    } else {
        let key: &[u8] = match ctx.src {
            Source::Chat if str_is(doc, kind, "image")? => b",\"image_url\":",
            Source::Chat if str_is(doc, kind, "document")? => b",\"file_url\":",
            _ => b",\"uri\":",
        };
        e.bytes(key)?;
        doc.write(doc.required(source, "uri")?, e)?;
    }
    e.bytes(b"}")
}
