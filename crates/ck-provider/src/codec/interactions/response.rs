//! Interactions responses (one JSON body, or SSE events) decoded to the canonical stream.
//!
//! New in cooker-next. The specification is the old arm's Interactions response pairs at
//! 546ca49d (`ck-translate/src/openai_interactions_response.rs` `interactions_to_openai_*`,
//! `interactions_claude.rs` `non_stream`/`State`, `gemini_interactions_response.rs`
//! `interactions_to_gemini_*`): the fields each of them read, published once as canonical
//! records that every client egress renders. Events are told apart by their JSON
//! `event_type`, as Go did (it ignored SSE event names); a payload that is not JSON, and
//! `[DONE]`, carry nothing.

use super::{request::node_bytes, tools::Identities};
use crate::codec::table::Table;
use crate::codec::{
    self, BodyMode, Error, Operation, Result,
    document::{Document, Value},
    encode::Encoder,
    event::{Emitter, Identity, Kind, Scope},
    json,
    source::Source,
    sse,
};
use crate::xlate::apply_patch::InputDecoder;
use ck_stream::Writer;

mod lifecycle;
mod step_scope;
mod steps;

const PROTOCOL: &[u8] = b",\"source\":{\"protocol\":\"interactions\"}";

/// Where Go read an interaction's usage (`translatorcommon.InteractionsUsage`).
const USAGE_PATHS: &[&str] = &[
    "interaction.usage",
    "usage",
    "metadata.total_usage",
    "metadata.usage",
    "interaction.metadata.total_usage",
    "interaction.metadata.usage",
];
/// Canonical usage counts and the Interactions names Go read them from, first present wins.
const USAGE_FIELDS: &[(&str, &[&str])] = &[
    ("input_tokens", &["input_tokens", "total_input_tokens"]),
    ("output_tokens", &["output_tokens", "total_output_tokens"]),
    ("total_tokens", &["total_tokens"]),
    (
        "cache_read_tokens",
        &[
            "cached_tokens",
            "total_cached_tokens",
            "cache_read_input_tokens",
            "cache_read_tokens",
        ],
    ),
    (
        "cache_write_tokens",
        &[
            "cache_creation_input_tokens",
            "cache_creation_tokens",
            "cache_write_tokens",
        ],
    ),
    ("reasoning_tokens", &["reasoning_tokens", "total_thought_tokens"]),
];

pub struct Ingress {
    owner: u64,
    source: Option<Source>,
    json: Option<json::Scanner>,
    sse: Option<sse::Scanner>,
    state: State,
    closed: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StepKind {
    Text,
    Thinking,
    Function,
}

/// One open Interactions step: its own canonical item and block.
struct Step {
    /// The step's Interactions `index`.
    index: u64,
    kind: StepKind,
    item: u64,
    tool: Option<u64>,
    custom: Option<Box<CustomInput>>,
}

/// An upstream may send arguments before assigning a Responses tool's name.
struct PendingCall {
    index: u64,
    id: Vec<u8>,
    raw: Vec<u8>,
    invalid: bool,
    permit: ck_stream::MetadataPermit,
}

struct CustomInput {
    wire_name: Vec<u8>,
    id: Vec<u8>,
    raw: Vec<u8>,
    patch: Option<InputDecoder>,
    snapshot: Option<Vec<u8>>,
    permit: ck_stream::MetadataPermit,
}

impl CustomInput {
    fn retained(&self, extra: usize) -> Result<usize> {
        self.raw
            .len()
            .checked_add(self.snapshot.as_ref().map_or(0, Vec::len))
            .and_then(|n| n.checked_add(extra))
            .ok_or(Error::Limit)
    }

    fn charge(&mut self, raw: usize, limit: usize) -> Result<()> {
        if raw > limit {
            return Err(Error::EventTooLarge);
        }
        // Raw fragments, decoded text, and the final strict re-scan share the bound.
        let bytes = raw
            .checked_mul(8)
            .and_then(|n| n.checked_add(self.wire_name.capacity()))
            .and_then(|n| n.checked_add(self.id.capacity()))
            .ok_or(Error::Limit)?;
        self.permit.resize(bytes)?;
        Ok(())
    }
}

struct State {
    emitter: Emitter,
    identity: Identity,
    /// `{id, model, created}` of every chunk, and the interaction's `environment_id` when
    /// one was named (Go's Chat pair wrote it on every chunk).
    base: Option<Document>,
    /// Whether the model names Antigravity: its sandbox tool names return to the client's.
    antigravity: bool,
    /// Whether the base `id` and `model` are synthesized: no event has supplied them yet.
    synthetic: [bool; 2],
    steps: Table<Step>,
    tools: Identities,
    _tool_permit: Option<ck_stream::MetadataPermit>,
    closed_patches: Table<u64>,
    pending_calls: Table<PendingCall>,
    has_patch_bridge: bool,
    limit: usize,
    next_item: u64,
    next_tool: u64,
    saw_tool: bool,
    finished: bool,
    terminal: bool,
}

impl Ingress {
    pub fn new(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        mode: BodyMode,
        limit: u64,
    ) -> Result<Self> {
        if operation != Operation::Generate {
            return Err(Error::Unsupported);
        }
        let buffered = mode == BodyMode::Buffered;
        Ok(Self {
            owner: owner.id(),
            source: Some(Source::new(owner)?),
            json: if buffered {
                Some(json::Scanner::new(owner, limit)?)
            } else {
                None
            },
            sse: if buffered {
                None
            } else {
                Some(sse::Scanner::new(owner, limit)?)
            },
            state: State {
                emitter: Emitter::new(identity),
                identity,
                base: None,
                antigravity: false,
                synthetic: [true; 2],
                steps: Table::new(owner)?,
                tools: Identities::new(),
                _tool_permit: None,
                closed_patches: Table::new(owner)?,
                pending_calls: Table::new(owner)?,
                has_patch_bridge: false,
                limit: usize::try_from(limit).map_err(|_| Error::Limit)?,
                next_item: 0,
                next_tool: 0,
                saw_tool: false,
                finished: false,
                terminal: false,
            },
            closed: false,
        })
    }
    pub(crate) fn with_tools(mut self, owner: &mut Writer, tools: Identities) -> Result<Self> {
        if !tools.is_empty() {
            let buckets = tools
                .capacity()
                .checked_mul(std::mem::size_of::<(Vec<u8>, crate::xlate::responses_tools::Identity)>() + 1)
                .ok_or(Error::Limit)?;
            let bytes = tools
                .iter()
                .try_fold(buckets, |bytes, (name, identity)| {
                    bytes
                        .checked_add(name.capacity())?
                        .checked_add(identity.name.capacity())?
                        .checked_add(identity.namespace.capacity())
                })
                .ok_or(Error::Limit)?;
            self.state._tool_permit = Some(owner.reserve_metadata(bytes)?);
            self.state.has_patch_bridge = tools.values().any(|tool| tool.apply_patch);
            self.state.tools = tools;
        }
        Ok(self)
    }

    fn result(&mut self, owner: &mut Writer, result: Result<()>) -> Result<()> {
        self.closed = result.is_err();
        if let Err(error) = &result
            && !matches!(error, Error::Storage(_))
            && !self.state.terminal
        {
            codec::upstream_failure(&mut self.state.emitter, owner, 502, "upstream")?;
        }
        result
    }
}

impl codec::ResponseIngress for Ingress {
    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        codec::upstream_failure(&mut self.state.emitter, owner, status, scope)
    }
    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            let source = self.source.as_mut().ok_or(Error::Closed)?;
            source.push_bytes(owner, bytes)?;
            if let Some(scanner) = &mut self.sse {
                scanner.advance(source, |event| self.state.sse(owner, source, event))?;
                source.release_before(scanner.consumed())?;
            } else {
                self.json.as_mut().ok_or(Error::Closed)?.advance(source)?;
            }
            Ok(())
        })();
        self.result(owner, result)
    }
    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            if let Some(scanner) = &mut self.sse {
                let source = self.source.as_ref().ok_or(Error::Closed)?;
                match scanner.finish(source, |event| self.state.sse(owner, source, event)) {
                    // An unterminated event after the completion carries nothing.
                    Err(Error::Truncated) if self.state.finished || self.state.terminal => {}
                    result => result?,
                }
            } else {
                self.json
                    .as_mut()
                    .ok_or(Error::Closed)?
                    .finish(self.source.as_ref().ok_or(Error::Closed)?)?;
                let doc = Document::from_scanned(
                    owner,
                    self.source.take().ok_or(Error::Closed)?,
                    self.json.take().ok_or(Error::Closed)?,
                )?;
                self.state.body(owner, &doc)?;
            }
            if self.state.terminal {
                return Ok(());
            }
            if !self.state.finished {
                return Err(Error::Truncated);
            }
            self.state
                .emitter
                .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
            Ok(())
        })();
        self.result(owner, result)?;
        self.closed = true;
        Ok(())
    }
}

/// `step.type`: `function_call`, `thought`, else text (`model_output` and the rest, as Go's
/// default branches).
fn step_kind(doc: &Document, step: usize) -> Result<StepKind> {
    if !matches!(doc.node(step)?.value, Value::Object) {
        return Ok(StepKind::Text);
    }
    Ok(match doc.member(step, "type")? {
        Some(n) if doc.string_is(n, "function_call")? => StepKind::Function,
        Some(n) if doc.string_is(n, "thought")? => StepKind::Thinking,
        _ => StepKind::Text,
    })
}

/// A step's signature (`interactionsSignature`).
fn signature(doc: &Document, step: usize) -> Result<Option<usize>> {
    if !matches!(doc.node(step)?.value, Value::Object) {
        return Ok(None);
    }
    first_nonblank(
        doc,
        &[
            doc.member(step, "signature")?,
            doc.member(step, "thought_signature")?,
            doc.member(step, "thoughtSignature")?,
            path(doc, step, "extra_content.google.thought_signature")?,
        ],
    )
}

/// The event's step `index`; Go read a missing or non-integer index as 0.
fn step_index(doc: &Document, root: usize) -> Result<u64> {
    match doc.member(root, "index")? {
        Some(n) => match doc.unsigned(n) {
            Ok(value) => Ok(value),
            Err(Error::Schema) => Ok(0),
            Err(error) => Err(error),
        },
        None => Ok(0),
    }
}

/// The first candidate whose text is not blank, as Go read an error code (`gjson` `String()`):
/// a number counts by its digits, `null` and a blank string do not count.
fn first_code(doc: &Document, candidates: &[Option<usize>]) -> Result<Option<usize>> {
    for &n in candidates.iter().flatten() {
        match doc.node(n)?.value {
            Value::Null => {}
            Value::String(_) => {
                if first_nonblank(doc, &[Some(n)])?.is_some() {
                    return Ok(Some(n));
                }
            }
            _ => return Ok(Some(n)),
        }
    }
    Ok(None)
}

/// `mapInteractionsErrorToGemini`'s status for a native error code.
fn error_status(doc: &Document, code: usize) -> Result<u64> {
    if let Value::Number(_) = doc.node(code)?.value {
        return Ok(match doc.unsigned(code) {
            Ok(n) if (400..600).contains(&n) => n,
            _ => 500,
        });
    }
    if !matches!(doc.node(code)?.value, Value::String(_)) {
        return Ok(500);
    }
    // Native codes are short; a longer value maps to no status.
    let mut text = String::new();
    let mut chars = doc.chars(code)?;
    while let Some(c) = chars.next_scalar()? {
        if text.len() > 32 {
            return Ok(500);
        }
        text.push(c.to_ascii_lowercase());
    }
    Ok(match text.trim() {
        "invalid_argument" => 400,
        "unauthenticated" => 401,
        "permission_denied" => 403,
        "not_found" => 404,
        "resource_exhausted" | "rate_limit_exceeded" => 429,
        "canceled" | "cancelled" => 499,
        "unavailable" => 503,
        "deadline_exceeded" => 504,
        "internal" => 500,
        other => match other.parse::<u64>() {
            Ok(n) if (400..600).contains(&n) => n,
            _ => 500,
        },
    })
}

/// Whether a string node contains `needle` (ASCII, any case).
fn contains_ignore_case(doc: &Document, node: usize, needle: &str) -> Result<bool> {
    if !matches!(doc.node(node)?.value, Value::String(_)) {
        return Ok(false);
    }
    let needle: Vec<char> = needle.chars().collect();
    let mut window: Vec<char> = Vec::with_capacity(needle.len());
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        if window.len() == needle.len() {
            window.remove(0);
        }
        window.push(c.to_ascii_lowercase());
        if window == needle {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Antigravity's sandbox tools (`antigravityIntrinsicBase`).
fn argument_bytes(owner: &mut Writer, doc: &Document, node: usize) -> Result<Vec<u8>> {
    if matches!(doc.node(node)?.value, Value::String(_)) {
        return node_bytes(doc, node);
    }
    let lease = crate::codec::encode::scratch(owner, |e| doc.write(node, e))?;
    let mut bytes = Vec::with_capacity(lease.len());
    while bytes.len() < lease.len() {
        bytes.extend_from_slice(lease.chunk(bytes.len())?);
    }
    Ok(bytes)
}

const SANDBOX_TOOLS: &[&str] = &["read_file", "write_file", "execute_code"];
const EXTERNAL_PREFIX: &str = "external_";

/// A call's name for the client: for an Antigravity model, one `external_` comes off a name
/// whose prefix chain ends in a sandbox tool (`AntigravityToolNameToClient`), undoing the
/// request side's rename.
fn tool_name(doc: &Document, name: usize, antigravity: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if !antigravity || !matches!(doc.node(name)?.value, Value::String(_)) {
        return doc.write(name, e);
    }
    let mut text = String::new();
    let mut chars = doc.chars(name)?;
    while let Some(c) = chars.next_scalar()? {
        if text.len() > 256 {
            return doc.write(name, e);
        }
        text.push(c);
    }
    match text.strip_prefix(EXTERNAL_PREFIX) {
        Some(base) if SANDBOX_TOOLS.contains(&base.trim_start_matches(EXTERNAL_PREFIX)) => e.string(base),
        _ => doc.write(name, e),
    }
}

/// A count as an unsigned integer; another kind of value counts as unreported.
fn count_of(doc: &Document, n: usize) -> Result<Option<u64>> {
    match doc.unsigned(n) {
        Ok(value) => Ok(Some(value)),
        Err(Error::Schema) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Uncached input the way Go's Claude pair read it (`setClaudeUsageFromInteractions`): a
/// reported `input_tokens` as it is, else the inclusive input less the cache read and write
/// counts above zero, never below zero.
fn uncached_input(doc: &Document, usage: usize) -> Result<Option<u64>> {
    if let Some(n) = doc.member(usage, "input_tokens")? {
        return count_of(doc, n);
    }
    let Some(total) = first(doc, usage, &["total_input_tokens", "prompt_tokens"])? else {
        return Ok(None);
    };
    let Some(total) = count_of(doc, total)? else {
        return Ok(None);
    };
    let mut cache = 0u64;
    for names in [
        &[
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cached_tokens",
            "total_cached_tokens",
        ][..],
        USAGE_FIELDS[4].1,
    ] {
        if let Some(n) = first(doc, usage, names)? {
            cache = cache.saturating_add(count_of(doc, n)?.unwrap_or(0));
        }
    }
    Ok(Some(total.saturating_sub(cache)))
}

/// A dotted path of object members below `node`.
fn path(doc: &Document, node: usize, dotted: &str) -> Result<Option<usize>> {
    let mut at = node;
    for key in dotted.split('.') {
        if !matches!(doc.node(at)?.value, Value::Object) {
            return Ok(None);
        }
        match doc.member(at, key)? {
            Some(n) => at = n,
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

/// The first of `paths` below `node` that is present (`first_existing`).
fn first(doc: &Document, node: usize, paths: &[&str]) -> Result<Option<usize>> {
    for p in paths {
        if let Some(n) = path(doc, node, p)? {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

/// The first candidate that is a non-empty string.
fn first_nonempty(doc: &Document, candidates: &[Option<usize>]) -> Result<Option<usize>> {
    for &candidate in candidates {
        if let Some(n) = candidate
            && matches!(doc.node(n)?.value, Value::String(_))
            && doc.chars(n)?.next_scalar()?.is_some()
        {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

/// The first candidate that is a string with a character other than white space.
fn first_nonblank(doc: &Document, candidates: &[Option<usize>]) -> Result<Option<usize>> {
    for &candidate in candidates {
        let Some(n) = candidate else {
            continue;
        };
        if !matches!(doc.node(n)?.value, Value::String(_)) {
            continue;
        }
        let mut chars = doc.chars(n)?;
        while let Some(c) = chars.next_scalar()? {
            if !c.is_whitespace() {
                return Ok(Some(n));
            }
        }
    }
    Ok(None)
}

fn members(base: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
    for n in base.children(base.root())? {
        let name = base.node(n)?.name.ok_or(Error::Schema)?;
        e.bytes(b",")?;
        base.write_name(name, e)?;
        e.bytes(b":")?;
        base.write(n, e)?;
    }
    Ok(())
}

/// Lists the synthesized base fields; Interactions has no creation time, so `created` is
/// always synthesized.
fn write_synthetic(fields: [bool; 2], created: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for (name, set) in [("id", fields[0]), ("model", fields[1]), ("created", created)] {
        if set {
            e.bytes(if first { b",\"synthetic\":[" } else { b"," })?;
            first = false;
            e.string(name)?;
        }
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(())
}
