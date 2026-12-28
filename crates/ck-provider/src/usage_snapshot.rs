//! Canonical input for usage accounting: the provider
//! normalizes usage once, and accounting reads only these snapshots.

use ck_stream::{Lease, Read, Reader, Writer};

use crate::codec::document::{Document, Value};
use crate::codec::event::Kind;
use crate::codec::{self, internal};

#[cfg(test)]
#[path = "usage_snapshot/tests.rs"]
mod tests;

/// The counts `usage_record::Tracker` records: one usage scope's latest canonical `x_ck.usage`
/// snapshot ([`Usage`]), read from the attempt's stream by a
/// runtime-owned reader, independently of client delivery and resume. A later snapshot
/// replaces the whole value; snapshots are never summed. `None` is an absent count, never zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CanonicalUsage {
    /// Inclusive input.
    pub input_tokens: Option<u64>,
    /// Inclusive output, reasoning included.
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub input_uncached_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    /// `cache_write_by_ttl["300"]`.
    pub cache_write_5m_tokens: Option<u64>,
    /// `cache_write_by_ttl["3600"]`.
    pub cache_write_1h_tokens: Option<u64>,
    /// `cache_write_by_ttl["1800"]`.
    pub cache_write_30m_tokens: Option<u64>,
    /// `cache_write_by_ttl["43200"]`.
    pub cache_write_12h_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    /// The tier the source's own usage reports ([`TIERS`]).
    pub service_tier: Option<String>,
    /// The billed units besides the token counts that the snapshot reports, in [`DIMENSIONS`]
    /// order. An unreported dimension is not listed.
    pub dimensions: Vec<(&'static str, Dimension)>,
    /// The snapshot is the scope's last authoritative one.
    pub final_snapshot: bool,
}

/// One billed unit's reported value. Each dimension keeps its own unit: counts of different
/// dimensions are never added or priced alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dimension {
    Count(u64),
    /// A unit that can be fractional, such as Codex's rollout budget units: the JSON number as
    /// the upstream spelled it, never rounded or converted to another unit.
    Decimal(String),
    Text(String),
}

/// What one [`DIMENSIONS`] row holds, and so which [`Dimension`] it records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    /// An unsigned integer: a token, call or tick count.
    Count,
    /// Any JSON number ([`Dimension::Decimal`]).
    Decimal,
    Text,
}

/// The billing dimensions accounting records besides the token counts: `(source protocol, path
/// in its native usage, record name, unit)`. Both accounting paths read these rows:
/// the canonical snapshot's `native` value, which keeps provider fields isolated, and the
/// legacy parsers' upstream usage object. A provider unit adds a row for each billed unit its
/// usage reports.
const DIMENSIONS: &[(&str, &[&str], &str, Unit)] = &[
    (
        "chat",
        &["prompt_tokens_details", "audio_tokens"],
        "input_audio_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["prompt_tokens_details", "text_tokens"],
        "input_text_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["prompt_tokens_details", "image_tokens"],
        "input_image_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["completion_tokens_details", "audio_tokens"],
        "output_audio_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["completion_tokens_details", "text_tokens"],
        "output_text_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["completion_tokens_details", "image_tokens"],
        "output_image_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["completion_tokens_details", "accepted_prediction_tokens"],
        "accepted_prediction_tokens",
        Unit::Count,
    ),
    (
        "chat",
        &["completion_tokens_details", "rejected_prediction_tokens"],
        "rejected_prediction_tokens",
        Unit::Count,
    ),
    ("anthropic", &["speed"], "speed", Unit::Text),
    ("anthropic", &["inference_geo"], "inference_geo", Unit::Text),
    (
        "anthropic",
        &["server_tool_use", "web_search_requests"],
        "web_search_requests",
        Unit::Count,
    ),
    (
        "anthropic",
        &["server_tool_use", "web_fetch_requests"],
        "web_fetch_requests",
        Unit::Count,
    ),
    // Meta segmentation: per-image and per-frame billing quantities.
    ("responses", &["images_processed"], "images_processed", Unit::Count),
    (
        "responses",
        &["video_frames_processed"],
        "video_frames_processed",
        Unit::Count,
    ),
    // xAI: the charge in its two currency units (10^10 ticks or 10^9 nano-USD per dollar), kept
    // apart and as reported, and the server-side tool counts billed per call or item.
    ("chat", &["cost_in_usd_ticks"], "cost_in_usd_ticks", Unit::Count),
    ("chat", &["cost_in_nano_usd"], "cost_in_nano_usd", Unit::Count),
    ("responses", &["cost_in_usd_ticks"], "cost_in_usd_ticks", Unit::Count),
    ("responses", &["cost_in_nano_usd"], "cost_in_nano_usd", Unit::Count),
    ("responses", &["num_sources_used"], "num_sources_used", Unit::Count),
    (
        "responses",
        &["num_server_side_tools_used"],
        "num_server_side_tools_used",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "web_search_calls"],
        "web_search_calls",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "x_search_calls"],
        "x_search_calls",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "x_posts_fetched"],
        "x_posts_fetched",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "x_users_fetched"],
        "x_users_fetched",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "code_interpreter_calls"],
        "code_interpreter_calls",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "file_search_calls"],
        "file_search_calls",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "document_search_calls"],
        "document_search_calls",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "image_generation_calls"],
        "image_generation_calls",
        Unit::Count,
    ),
    (
        "responses",
        &["server_side_tool_usage_details", "mcp_calls"],
        "mcp_calls",
        Unit::Count,
    ),
    // Codex: rollout budget units, a quota unit that is neither tokens nor currency.
    (
        "responses",
        &["codex_rollout_budget_units"],
        "codex_rollout_budget_units",
        Unit::Decimal,
    ),
    // xAI images and video jobs: the charge, the one billed unit a video job reports.
    ("xai-images", &["cost_in_usd_ticks"], "cost_in_usd_ticks", Unit::Count),
    ("xai", &["cost_in_usd_ticks"], "cost_in_usd_ticks", Unit::Count),
];

/// The service tier inside a source's native usage: `(protocol, member)`.
const TIERS: &[(&str, &str)] = &[("anthropic", "service_tier"), ("gemini", "serviceTier")];

/// The [`DIMENSIONS`] rows of one source protocol: `(path, record name, unit)`.
pub(crate) fn dimension_rows(protocol: &str) -> impl Iterator<Item = (&'static [&'static str], &'static str, Unit)> {
    DIMENSIONS
        .iter()
        .filter(move |row| row.0 == protocol)
        .map(|&(_, path, name, unit)| (path, name, unit))
}

/// The usage member holding one source protocol's service tier ([`TIERS`]).
pub(crate) fn tier_member(protocol: &str) -> Option<&'static str> {
    TIERS.iter().find(|row| row.0 == protocol).map(|row| row.1)
}

/// Response facts the usage record keeps besides counts, read from the same stream: the
/// `response.start` model and the last chunk `service_tier`. A later value replaces an earlier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseFacts {
    pub model: Option<String>,
    pub service_tier: Option<String>,
}

/// One attempt's usage by scope: the attempt's own, and one per upstream response, tool
/// model or video job a codec reported apart from it (`scope` beside `usage`, such as
/// `tool:<model>` or `job:<id>`). A snapshot replaces only its own scope's; scopes are never
/// summed or merged. Every published scope is kept: each needs its own usage record in the
/// attempt's stream, so the stream's storage limit bounds the map, and no reported usage is
/// dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// `(scope, last snapshot)` in first-reported order; `None` is the attempt's own scope.
    scopes: Vec<(Option<String>, CanonicalUsage)>,
    /// Each scope's slot in `scopes`.
    slots: std::collections::HashMap<Option<String>, usize>,
    /// The attempt's choice-scoped snapshots by choice index, latest per choice ([`Self::choice`]).
    choices: Vec<(u64, CanonicalUsage)>,
    /// Choice-derived usage is a fallback, never a replacement for an attempt-wide report.
    choice_attempt: Option<CanonicalUsage>,
}

impl Usage {
    /// The attempt's own last snapshot, falling back to choice-scoped usage.
    pub fn attempt(&self) -> Option<&CanonicalUsage> {
        self.slots
            .get(&None)
            .map(|&slot| &self.scopes[slot].1)
            .or(self.choice_attempt.as_ref())
    }

    /// Fill the attempt's token projection from choice usage only when the root did not
    /// report any billable count. Keep the root's independent metadata and explicit zeros.
    fn fill_missing_root_counts(&mut self) {
        let (Some(&slot), Some(choice)) = (self.slots.get(&None), &self.choice_attempt) else {
            return;
        };
        let root = &mut self.scopes[slot].1;
        if root.total_tokens.is_none() && root.input_tokens.is_none() && root.output_tokens.is_none() {
            root.total_tokens = choice.total_tokens;
            root.input_tokens = choice.input_tokens;
            root.output_tokens = choice.output_tokens;
            root.input_uncached_tokens = root.input_uncached_tokens.or(choice.input_uncached_tokens);
            root.cache_read_tokens = root.cache_read_tokens.or(choice.cache_read_tokens);
            root.cache_write_tokens = root.cache_write_tokens.or(choice.cache_write_tokens);
            root.cache_write_5m_tokens = root.cache_write_5m_tokens.or(choice.cache_write_5m_tokens);
            root.cache_write_1h_tokens = root.cache_write_1h_tokens.or(choice.cache_write_1h_tokens);
            root.cache_write_30m_tokens = root.cache_write_30m_tokens.or(choice.cache_write_30m_tokens);
            root.cache_write_12h_tokens = root.cache_write_12h_tokens.or(choice.cache_write_12h_tokens);
            root.reasoning_tokens = root.reasoning_tokens.or(choice.reasoning_tokens);
        }
    }

    /// The last snapshot of every named scope, in first-reported order.
    pub fn scoped(&self) -> impl Iterator<Item = (&str, &CanonicalUsage)> {
        self.scopes
            .iter()
            .filter_map(|(scope, usage)| scope.as_deref().map(|scope| (scope, usage)))
    }

    /// Replaces `scope`'s snapshot, or opens the scope.
    pub fn replace(&mut self, scope: Option<String>, usage: CanonicalUsage) {
        match self.slots.get(&scope) {
            Some(&slot) => self.scopes[slot].1 = usage,
            None => {
                self.slots.insert(scope.clone(), self.scopes.len());
                self.scopes.push((scope, usage));
            }
        }
    }

    /// Replaces choice `index`'s snapshot. Each choice reports the shared prompt and its own
    /// completion (Kimi's `choices[i].usage`): the attempt's usage is the prompt once and the
    /// completions summed. A single choice's reported total needs no combination.
    fn choice(&mut self, index: u64, usage: CanonicalUsage) {
        match self.choices.iter_mut().find(|(i, _)| *i == index) {
            Some((_, slot)) => *slot = usage.clone(),
            None => self.choices.push((index, usage.clone())),
        }
        let sum = |count: fn(&CanonicalUsage) -> Option<u64>| {
            self.choices
                .iter()
                .filter_map(|(_, c)| count(c))
                .reduce(u64::saturating_add)
        };
        let output_tokens = sum(|c| c.output_tokens);
        let aggregate_total = || usage.input_tokens.zip(output_tokens).map(|(a, b)| a.saturating_add(b));
        let total_tokens = if self.choices.len() == 1 {
            usage.total_tokens.or_else(aggregate_total)
        } else {
            aggregate_total()
        };
        self.choice_attempt = Some(CanonicalUsage {
            output_tokens,
            reasoning_tokens: sum(|c| c.reasoning_tokens),
            total_tokens,
            final_snapshot: self.choices.iter().all(|(_, c)| c.final_snapshot),
            ..usage
        });
    }
}

/// Canonical chunk producers write the key literally. Keep the end of each span
/// so a key split across frames still reaches the decoder.
fn may_have_service_tier(owner: &Writer, lease: &Lease) -> codec::Result<bool> {
    if lease.record().start.generation != owner.id() {
        return Err(codec::Error::Position);
    }
    const KEY: &[u8] = b"\"service_tier\"";
    const OVERLAP: usize = KEY.len() - 1;
    let mut boundary = [0; OVERLAP * 2];
    let mut left = 0;
    let mut found = false;
    lease.visit(|chunk| {
        if found {
            return;
        }
        let right = chunk.len().min(OVERLAP);
        boundary[OVERLAP..OVERLAP + right].copy_from_slice(&chunk[..right]);
        found = memchr::memmem::find(chunk, KEY).is_some()
            || memchr::memmem::find(&boundary[OVERLAP - left..OVERLAP + right], KEY).is_some();
        left = right;
        boundary[OVERLAP - left..OVERLAP].copy_from_slice(&chunk[chunk.len() - left..]);
    })?;
    Ok(found)
}

/// Reads one attempt's response stream from its first record to its terminal: the last
/// usage snapshot of each scope, and the response facts. `stream` is an allocation handle on
/// the stream and `reader` attaches at its start. The runtime runs this once per attempt
/// (`Registry::spawn`), so no client delivery or resume accounts usage.
pub async fn read(stream: Writer, mut reader: impl std::borrow::BorrowMut<Reader>) -> (Usage, ResponseFacts) {
    let mut stream = reader.borrow_mut().isolated_decoder(&stream);
    let mut usage = Usage::default();
    let mut facts = ResponseFacts::default();
    while let Some(Read::Record(lease)) = reader.borrow_mut().next().await {
        // Only these kinds state usage or a response fact; the others need no parse.
        let kind = lease.record().kind;
        if ![Kind::Usage, Kind::ResponseStart, Kind::Chunk]
            .iter()
            .any(|&read| read as u32 == kind)
        {
            continue;
        }
        let candidate = if kind == Kind::Chunk as u32 {
            may_have_service_tier(&stream, &lease)
        } else {
            Ok(true)
        };
        let observed = candidate.and_then(|found| {
            if !found {
                return Ok(());
            }
            internal::decode(&mut stream, lease).and_then(|(kind, doc)| match kind {
                Kind::Usage => observe(&doc, &mut usage),
                Kind::ResponseStart => text(&doc, "model").map(|model| {
                    if let Some(model) = model {
                        facts.model = model;
                    }
                }),
                Kind::Chunk => text(&doc, "service_tier").map(|tier| {
                    if let Some(tier) = tier {
                        facts.service_tier = tier;
                    }
                }),
                _ => Ok(()),
            })
        });
        if let Err(error) = observed {
            // The producer validated every record it published; only storage loss gets here.
            tracing::warn!(%error, "usage reader stopped before the stream's terminal");
            break;
        }
    }
    usage.fill_missing_root_counts();
    (usage, facts)
}

/// Replaces the snapshot of the scope a `usage` record names with the record's.
pub fn observe(doc: &Document, usage: &mut Usage) -> codec::Result<()> {
    let snapshot = snapshot(doc)?;
    match (text(doc, "scope")?.flatten(), choice_index(doc)?) {
        (None, Some(index)) => usage.choice(index, snapshot),
        (scope, _) => usage.replace(scope, snapshot),
    }
    Ok(())
}

fn snapshot(doc: &Document) -> codec::Result<CanonicalUsage> {
    let usage = doc.required(doc.root(), "usage")?;
    let count = |parent: usize, name: &str| -> codec::Result<Option<u64>> {
        match doc.member(parent, name)? {
            Some(node) if !matches!(doc.node(node)?.value, Value::Null) => doc.unsigned(node).map(Some),
            _ => Ok(None),
        }
    };
    let ttl = doc
        .member(usage, "cache_write_by_ttl")?
        .filter(|&node| doc.node(node).is_ok_and(|n| matches!(n.value, Value::Object)));
    let by_ttl = |seconds: &str| ttl.map_or(Ok(None), |ttl| count(ttl, seconds));
    Ok(CanonicalUsage {
        input_tokens: count(usage, "input_tokens")?,
        output_tokens: count(usage, "output_tokens")?,
        total_tokens: count(usage, "total_tokens")?,
        input_uncached_tokens: count(usage, "input_uncached_tokens")?,
        cache_read_tokens: count(usage, "cache_read_tokens")?,
        cache_write_tokens: count(usage, "cache_write_tokens")?,
        cache_write_5m_tokens: by_ttl("300")?,
        cache_write_1h_tokens: by_ttl("3600")?,
        cache_write_30m_tokens: by_ttl("1800")?,
        cache_write_12h_tokens: by_ttl("43200")?,
        reasoning_tokens: count(usage, "reasoning_tokens")?,
        service_tier: native_tier(doc, usage)?,
        dimensions: dimensions(doc, usage)?,
        final_snapshot: match doc.member(usage, "final")? {
            Some(node) => matches!(doc.node(node)?.value, Value::Bool(true)),
            None => false,
        },
    })
}

/// The node at `path` below `node`, through objects only.
fn at(doc: &Document, mut node: usize, path: &[&str]) -> codec::Result<Option<usize>> {
    for name in path {
        if !matches!(doc.node(node)?.value, Value::Object) {
            return Ok(None);
        }
        match doc.member(node, name)? {
            Some(child) => node = child,
            None => return Ok(None),
        }
    }
    Ok(Some(node))
}

/// The value of one dimension in its row's unit. Null, a count that is not an unsigned integer
/// and a value of another kind report nothing the record can name, so the dimension stays absent.
fn dimension(doc: &Document, node: usize, unit: Unit) -> codec::Result<Option<Dimension>> {
    match (doc.node(node)?.value, unit) {
        (Value::Unsigned(_) | Value::Number(_), Unit::Count) => match doc.unsigned(node) {
            Ok(n) => Ok(Some(Dimension::Count(n))),
            Err(codec::Error::Schema) => Ok(None),
            Err(error) => Err(error),
        },
        (Value::Number(number), Unit::Decimal) => {
            let mut cursor = doc.source(number)?.cursor(number.span)?;
            let mut text = String::new();
            while let Some(b) = cursor.next_byte()? {
                text.push(char::from(b));
            }
            Ok(Some(Dimension::Decimal(text)))
        }
        (Value::String(_) | Value::Text(_), Unit::Text) => string(doc, node).map(|text| Some(Dimension::Text(text))),
        _ => Ok(None),
    }
}

/// The native value of `usage` and its source protocol.
fn native(doc: &Document, usage: usize) -> codec::Result<Option<(usize, String)>> {
    let Some(native) = doc.member(usage, "native")? else {
        return Ok(None);
    };
    match (doc.member(native, "protocol")?, doc.member(native, "value")?) {
        (Some(protocol), Some(value)) if matches!(doc.node(protocol)?.value, Value::String(_) | Value::Text(_)) => {
            Ok(Some((value, string(doc, protocol)?)))
        }
        _ => Ok(None),
    }
}

fn dimensions(doc: &Document, usage: usize) -> codec::Result<Vec<(&'static str, Dimension)>> {
    let mut found = Vec::new();
    if let Some((value, protocol)) = native(doc, usage)? {
        for (path, name, unit) in dimension_rows(&protocol) {
            if let Some(node) = at(doc, value, path)?
                && let Some(value) = dimension(doc, node, unit)?
            {
                found.push((name, value));
            }
        }
    }
    Ok(found)
}

fn native_tier(doc: &Document, usage: usize) -> codec::Result<Option<String>> {
    if let Some((value, protocol)) = native(doc, usage)?
        && let Some(member) = tier_member(&protocol)
        && let Some(node) = at(doc, value, &[member])?
        && let Some(Dimension::Text(tier)) = dimension(doc, node, Unit::Text)?
    {
        return Ok(Some(tier));
    }
    Ok(None)
}

/// The `x_ck.choice_index` a record is scoped to.
fn choice_index(doc: &Document) -> codec::Result<Option<u64>> {
    match at(doc, doc.root(), &["x_ck", "choice_index"])? {
        Some(node) => doc.unsigned(node).map(Some),
        None => Ok(None),
    }
}

/// The root member `name`: `None` when absent, `Some(None)` for `null`, else its text.
fn text(doc: &Document, name: &str) -> codec::Result<Option<Option<String>>> {
    let Some(node) = doc.member(doc.root(), name)? else {
        return Ok(None);
    };
    if matches!(doc.node(node)?.value, Value::Null) {
        return Ok(Some(None));
    }
    string(doc, node).map(|text| Some(Some(text)))
}

fn string(doc: &Document, node: usize) -> codec::Result<String> {
    let mut text = String::new();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(text)
}
