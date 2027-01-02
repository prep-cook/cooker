//! The Interactions request: the destination capability and the request egress.
//!
//! The internal request becomes one Interactions body:
//! `model`, `input` steps (`user_input`, `model_output`, `thought`, `function_call`,
//! `function_result`), `stream`, `system_instruction`, `generation_config`, `tools` and the
//! session fields. Where a member is written differently for each client protocol, the
//! egress follows the request's `x_ck.original_protocol`. A Gemini signature goes back in a
//! `thought` step: with the thought it signs, or ahead of the call it signs. A signed text has
//! no such place, and other providers' signatures are not sent. The first unsigned call of a
//! Chat or Messages turn takes the same placeholder as in Gemini generation.

use super::tools::{self as declarations, Identities};
use crate::boundary::is;
use crate::codec::gemini::request_search;
use crate::codec::{
    self, Capability, Error, Operation, RequestView, Result, ValidatedRequest,
    chat::request::gemini,
    document::{Document, Value},
    encode::{self, Encoder},
};
use crate::gostr::GoStr;
use ck_stream::{ScratchLease, Writer};

mod calls;
mod choice;
mod generation;
mod input;

use calls::{History, check_names, tools};
use generation::generation_config;
use input::{Part, input, part_kind};

/// The capability key of the Interactions destination.
pub const DESTINATION: &str = "interactions";

pub struct InteractionsCapability;

impl Capability for InteractionsCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn validate(&self, view: RequestView<'_>) -> Result<()> {
        validate(view)
    }
}

/// The Interactions request egress. `model` is the upstream model the attempt sends (the
/// pairs' `ctx.model`); `upstream_stream` whether the upstream streams.
pub struct Egress<'a> {
    pub model: &'a str,
    pub upstream_stream: bool,
}

impl codec::RequestEgress for Egress<'_> {
    fn encode(&self, request: &ValidatedRequest<'_>, owner: &mut Writer) -> Result<ScratchLease> {
        self.encode_with_tools(request, owner, true).map(|(lease, _)| lease)
    }
}

impl Egress<'_> {
    fn antigravity(&self) -> bool {
        self.model.go_lower().contains("antigravity")
    }

    pub(crate) fn encode_with_tools(
        &self,
        request: &ValidatedRequest<'_>,
        owner: &mut Writer,
        gemini_upstream: bool,
    ) -> Result<(ScratchLease, Identities)> {
        let view = request.for_destination(DESTINATION)?;
        view.document.check_owner(owner)?;
        if view.operation != Operation::Generate {
            return Err(Error::Unsupported);
        }
        let declarations = declarations::from_responses(view.document)?
            .then(|| declarations::declarations(view.document, owner))
            .transpose()?;
        let tools = declarations.as_deref().map(declarations::winners);
        let identities = match &tools {
            Some(tools) => declarations::identities(tools, self.antigravity())?,
            None => Identities::new(),
        };
        let lease = encode::scratch(owner, |e| write(view, self, tools.as_deref(), gemini_upstream, e))?;
        Ok((lease, identities))
    }
}

/// The client protocol whose pair the egress follows where the pairs differ.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Chat,
    Anthropic,
    Gemini,
    Responses,
    Other,
}

fn source(doc: &Document) -> Result<Source> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(Source::Other);
    };
    Ok(if is(doc, x, "original_protocol", "chat")? {
        Source::Chat
    } else if is(doc, x, "original_protocol", "anthropic")? {
        Source::Anthropic
    } else if is(doc, x, "original_protocol", "gemini")? {
        Source::Gemini
    } else if is(doc, x, "original_protocol", "responses")? {
        Source::Responses
    } else {
        Source::Other
    })
}

// ---------------------------------------------------------------------------------------
// Validation

/// The fence: the generation operation only (a count has no Interactions endpoint and is
/// refused by the executor; there is no native compact), string roles the pairs know, no user
/// turn that only unsendable attachments filled (`UserTurnDrops` of the pairs), and no names
/// repeated without end.
pub fn validate(view: RequestView<'_>) -> Result<()> {
    if view.operation == Operation::Compact {
        return Err(Error::Unsupported);
    }
    let doc = view.document;
    let root = doc.root();
    crate::boundary::string(doc, doc.required(root, "model")?)?;
    let messages = doc.required(root, "messages")?;
    if !matches!(doc.node(messages)?.value, Value::Array) {
        return Err(Error::Schema);
    }
    let src = source(doc)?;
    for message in doc.children(messages)? {
        let role = doc.required(message, "role")?;
        crate::boundary::string(doc, role)?;
        if !str_is(doc, role, "user")? {
            continue;
        }
        let Some(content) = doc.member(message, "content")? else {
            continue;
        };
        if !matches!(doc.node(content)?.value, Value::Array) {
            continue;
        }
        let (mut dropped, mut sendable) = (false, false);
        for part in doc.children(content)? {
            match part_kind(doc, part)? {
                Part::Unsendable => dropped = true,
                Part::Text => sendable |= text_sendable(doc, part, src)?,
                Part::Skip => {}
                _ => sendable = true,
            }
        }
        if dropped && !sendable {
            return Err(Error::Unsupported);
        }
    }
    check_names(doc)?;
    choice::check(doc, src)?;
    response_format(doc, src)?;
    view.media.validate_registrations(doc, 0)?;
    Ok(())
}

/// Whether a text part keeps a user turn: any text for a Chat client, text that is not only
/// whitespace for the others.
fn text_sendable(doc: &Document, part: usize, src: Source) -> Result<bool> {
    let Some(text) = doc.member(part, "text")? else {
        return Ok(false);
    };
    Ok(if src == Source::Chat {
        !empty(doc, text)?
    } else {
        !blank(doc, text)?
    })
}

fn empty(doc: &Document, node: usize) -> Result<bool> {
    if !string_like(doc, node)? {
        return Ok(true);
    }
    Ok(doc.chars(node)?.next_scalar()?.is_none())
}

/// Go `strings.TrimSpace(s) == ""`.
fn blank(doc: &Document, node: usize) -> Result<bool> {
    if !string_like(doc, node)? {
        return Ok(true);
    }
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        if !c.is_whitespace() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Writes a string node as a JSON string; any other value as the string of its JSON (Go
/// `sjson.Set` of `gjson.Result.String()`).
fn quoted(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    if string_like(doc, node)? {
        doc.write(node, e)
    } else {
        e.quoted_json(|e| doc.write(node, e))
    }
}

/// Whether `node` is the string `value` (false for any other value).
fn str_is(doc: &Document, node: usize, value: &str) -> Result<bool> {
    Ok(string_like(doc, node)? && doc.string_is(node, value)?)
}

/// The text of a string node (for the rare members read whole, such as a data URL).
fn text(doc: &Document, node: usize) -> Result<String> {
    let mut out = String::new();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        out.push(c);
    }
    Ok(out)
}

fn string_like(doc: &Document, node: usize) -> Result<bool> {
    Ok(matches!(
        doc.node(node)?.value,
        Value::String(_) | Value::Text(_) | Value::Id(_) | Value::Fragments | Value::Utf8Media
    ))
}

fn is_lower(doc: &Document, parent: usize, key: &str, value: &str) -> Result<bool> {
    let Some(node) = doc.member(parent, key)? else {
        return Ok(false);
    };
    if !string_like(doc, node)? {
        return Ok(false);
    }
    Ok(text(doc, node)?.trim().go_lower() == value)
}

// ---------------------------------------------------------------------------------------
// Encoding

struct Ctx<'v> {
    view: RequestView<'v>,
    doc: &'v Document,
    src: Source,
    responses: bool,
    /// `isAntigravityModel`: client tool names that collide with the agent's sandbox tools
    /// get one more `external_`, and the token limit moves to `agent_config`.
    antigravity: bool,
    history: History<'v>,
    gemini_upstream: bool,
    search: bool,
}

fn write(
    view: RequestView<'_>,
    egress: &Egress<'_>,
    native_tools: Option<&[crate::xlate::responses_tools::Descriptor<'_>]>,
    gemini_upstream: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = view.document;
    let src = source(doc)?;
    let antigravity = egress.antigravity();
    let search = gemini_upstream
        && !antigravity
        && request_search::selected(doc, native_tools.is_some_and(|tools| !tools.is_empty()))?;
    doc.with_table(|table| {
        let ctx = Ctx {
            view,
            doc,
            src,
            responses: native_tools.is_some(),
            antigravity,
            history: History::read(doc, table)?,
            gemini_upstream,
            search,
        };
        body(&ctx, egress, native_tools, e)
    })?;
    // Schema conversion needs the scratch table that the call history just released.
    if let Some(format) = response_format(doc, src)? {
        format.write(doc, e)?;
    }
    e.bytes(b"}")
}

fn body(
    ctx: &Ctx<'_>,
    egress: &Egress<'_>,
    native_tools: Option<&[crate::xlate::responses_tools::Descriptor<'_>]>,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = ctx.doc;
    let root = doc.root();
    e.bytes(b"{\"model\":")?;
    if egress.model.trim().is_empty() {
        quoted(doc, doc.required(root, "model")?, e)?;
    } else {
        e.string(egress.model)?;
    }
    e.bytes(b",\"input\":[")?;
    input(ctx, e)?;
    e.bytes(b"]")?;
    stream(ctx, egress, e)?;
    if ctx.src == Source::Chat {
        session(ctx, e)?;
    }
    system_instruction(ctx, e)?;
    generation_config(ctx, e)?;
    if ctx.src == Source::Chat {
        if let Some(modalities) = doc.member(root, "modalities")? {
            e.bytes(b",\"response_modalities\":")?;
            doc.write(modalities, e)?;
        }
        if let Some(tier) = doc.member(root, "service_tier")?
            && string_like(doc, tier)?
        {
            e.bytes(b",\"service_tier\":")?;
            doc.write(tier, e)?;
        }
    }
    if let Some(raw) = native_tools {
        declarations::write(raw, ctx.antigravity, ctx.search, e)
    } else {
        tools(ctx, e)
    }
}

enum Format {
    Text,
    Json(Option<usize>),
}

fn response_format(doc: &Document, src: Source) -> Result<Option<Format>> {
    let Some(format) = doc.member(doc.root(), "response_format")? else {
        return Ok(None);
    };
    if src == Source::Other || matches!(doc.node(format)?.value, Value::Null) {
        return Ok(None);
    }
    if is(doc, format, "type", "text")? || gemini::plain_text(doc, format)? {
        return Ok(Some(Format::Text));
    }
    let schema = if src == Source::Gemini {
        gemini::json_mode(doc, format)?
    } else if let Some(nested) = doc.member(format, "json_schema")? {
        doc.member(nested, "schema")?
    } else {
        None
    };
    Ok(Some(Format::Json(schema)))
}

impl Format {
    fn write(self, doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
        e.bytes(b",\"response_format\":{\"type\":\"text\"")?;
        if let Self::Json(schema) = self {
            e.bytes(b",\"mime_type\":\"application/json\"")?;
            if let Some(schema) = schema {
                e.bytes(b",\"schema\":")?;
                gemini::write_schema(doc, schema, e)?;
            }
        }
        e.bytes(b"}")
    }
}

/// `stream`: a Gemini client's pair always names it; the others copy the client's member, or
/// write `true` for a streaming upstream.
fn stream(ctx: &Ctx<'_>, egress: &Egress<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let client = doc.member(doc.root(), "stream")?;
    let value = match (ctx.src, client) {
        (Source::Gemini, _) => Some(egress.upstream_stream),
        (_, Some(n)) => Some(matches!(doc.node(n)?.value, Value::Bool(true))),
        (_, None) => egress.upstream_stream.then_some(true),
    };
    if let Some(value) = value {
        e.bytes(if value {
            b",\"stream\":true"
        } else {
            b",\"stream\":false"
        })?;
    }
    Ok(())
}

/// A Chat client's continuation members, kept as `x_ck.original` entries:
/// `previous_interaction_id` from `previous_response_id` or `previous_interaction_id`,
/// `environment_id` from `environment_id` or `environment.id`, and `agent_config` as it is.
fn session(ctx: &Ctx<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let previous = first_nonblank_original(doc, &["/previous_response_id", "/previous_interaction_id"])?;
    if let Some(previous) = previous {
        e.bytes(b",\"previous_interaction_id\":")?;
        doc.write(previous, e)?;
    }
    let environment = match first_nonblank_original(doc, &["/environment_id"])? {
        Some(n) => Some(n),
        None => match original(doc, "/environment")? {
            Some(env) => doc.member(env, "id")?.filter(|&n| !blank(doc, n).unwrap_or(true)),
            None => None,
        },
    };
    if let Some(environment) = environment {
        e.bytes(b",\"environment_id\":")?;
        quoted(doc, environment, e)?;
    }
    if let Some(config) = original(doc, "/agent_config")? {
        e.bytes(b",\"agent_config\":")?;
        doc.write(config, e)?;
    }
    Ok(())
}

/// The value of the Chat `x_ck.original` entry at `pointer`.
fn original(doc: &Document, pointer: &str) -> Result<Option<usize>> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(None);
    };
    let Some(list) = doc.member(x, "original")? else {
        return Ok(None);
    };
    for entry in doc.children(list)? {
        if is(doc, entry, "protocol", "chat")? && is(doc, entry, "pointer", pointer)? {
            return doc.member(entry, "value");
        }
    }
    Ok(None)
}

fn first_nonblank_original(doc: &Document, pointers: &[&str]) -> Result<Option<usize>> {
    for pointer in pointers {
        if let Some(value) = original(doc, pointer)?
            && string_like(doc, value)?
            && !blank(doc, value)?
        {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// `system_instruction`: the texts of the system and developer messages, joined by newlines.
fn system_instruction(ctx: &Ctx<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let messages = doc.required(doc.root(), "messages")?;
    let mut texts = Vec::new();
    for message in doc.children(messages)? {
        if is(doc, message, "role", "system")? || is(doc, message, "role", "developer")? {
            // A Gemini `systemInstruction.text` wins over its parts.
            if ctx.src == Source::Gemini
                && let Some(text) = gemini_original(doc, message, "/text")?
                && string_like(doc, text)?
            {
                texts.push(text);
                continue;
            }
            if let Some(content) = doc.member(message, "content")? {
                collect_texts(doc, content, &mut texts)?;
            }
        }
    }
    if texts.is_empty() {
        return Ok(());
    }
    e.bytes(b",\"system_instruction\":\"")?;
    for (i, &text) in texts.iter().enumerate() {
        if i > 0 {
            e.bytes(b"\\n")?;
        }
        doc.write_contents(text, e)?;
    }
    e.bytes(b"\"")
}

/// The value of the Gemini `original` entry at `pointer` bound to `node`.
fn gemini_original(doc: &Document, node: usize, pointer: &str) -> Result<Option<usize>> {
    for entry in doc.origins(node)? {
        if is(doc, entry, "protocol", "gemini")? && is(doc, entry, "pointer", pointer)? {
            return doc.member(entry, "value");
        }
    }
    Ok(None)
}

/// The non-empty texts of a content: a string, or the text parts of an array.
fn collect_texts(doc: &Document, content: usize, out: &mut Vec<usize>) -> Result<()> {
    if string_like(doc, content)? {
        if !empty(doc, content)? {
            out.push(content);
        }
        return Ok(());
    }
    if matches!(doc.node(content)?.value, Value::Array) {
        for part in doc.children(content)? {
            if is(doc, part, "type", "text")?
                && let Some(text) = doc.member(part, "text")?
                && !empty(doc, text)?
            {
                out.push(text);
            }
        }
    }
    Ok(())
}

pub(super) fn node_bytes(doc: &Document, node: usize) -> Result<Vec<u8>> {
    text(doc, node).map(String::into_bytes)
}
