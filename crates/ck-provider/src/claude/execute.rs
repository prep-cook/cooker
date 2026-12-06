// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/claude/execute.rs
//! The Claude executor over the internal stream (`docs/EXECUTION-CONTRACT.md`): Messages
//! generation, count_tokens and compaction through the Anthropic codecs.
//!
//! The upload is the Anthropic request egress of the attempt's fence. The pipeline in
//! `claude.rs` prepares it as it prepares a Claude client's body: the cloak, identity, cache
//! policy, betas and headers are those of the old path. The response reaches
//! `anthropic::response::Ingress` chunk by chunk. A compact is Anthropic's native compaction
//! (owner ruling, Q7 reversal): a buffered Messages call with `"compaction":{"type":"summarize"}`
//! and the compaction beta, whose one signed block later requests replay unchanged.
//!
//! Contract G5: an Anthropic request the OAuth cloak or the Claude Code identity shapes is
//! prepared from the client's own body ([`crate::types::Client::original`]) exactly as the old
//! route prepares it, because detection reads the client's member order and `cch` signs the
//! bytes the cloak built from them. The fence still validates it first.
//!
//! Thinking replay: an Anthropic client's request on a credential and model replay serves is
//! prepared the same way, so the old route's sanitizing and thinking recovery still apply. Its
//! cached turns are restored into the client's body before preparation, and the response is
//! cached only once the canonical ingress published `done` ([`ClaudeIngress`]).

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use crate::codec::anthropic::request::{AnthropicCapability, Budget, Egress};
use crate::codec::anthropic::response::Ingress;
use crate::codec::document::{Document, Value};
use crate::codec::{self, BodyMode, Operation, RequestEgress, ResponseIngress, ValidatedRequest};
use crate::exec::{CaptureEvent, ExecError, FailureScope, ResponseBody, UsageSink};
use crate::format::Format;
use ck_config::Config;
use ck_stream::{ScratchLease, Writer};
use futures_util::StreamExt;

use super::{
    ClaudeExecutor, Completion, Ctx, Delegation, Input, Prepared, RawResponse, base_model, detect, fast_request_error,
    header_value, replay, stream, telemetry,
};
use crate::types::{Attempt, Body, Client, Counted, Execute, Request, Streams, Upstream};

/// The capability key of the Anthropic Messages API.
pub const DESTINATION: &str = "anthropic";

/// The old route's refusal of a compaction, which only the contract path sends natively. It
/// names no upstream: members see it.
pub(super) const NO_COMPACT: &str = "This model does not support compaction; choose a model that does.";

impl Execute for ClaudeExecutor {
    type Capability = AnthropicCapability;
    type Ingress = ClaudeIngress;

    fn capability(&self, attempt: &Attempt<'_>) -> AnthropicCapability {
        capability(attempt)
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<ClaudeIngress>, ExecError> {
        // Boxed like the old path: the prepared request future is large.
        Box::pin(self.messages(attempt, request, streams, None)).await
    }

    async fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<ClaudeIngress>, ExecError> {
        Box::pin(self.count(attempt, request, streams, Delegation::default())).await
    }

    async fn compact(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<ClaudeIngress>, ExecError> {
        Box::pin(self.messages(attempt, request, streams, None)).await
    }
}

/// The `max_tokens` Messages gets for a request without one: the `model-catalog` override, else
/// the `max_completion_tokens` of a model a Claude credential registered, else the value a
/// `requests.payload.default` rule sets for this model. `None` makes the fence refuse such a
/// request, so the scheduler skips this candidate instead of sending a guessed value (owner
/// ruling Q-H).
fn default_max_tokens(cfg: &Config, model: &str, headers: &http::HeaderMap) -> Option<u64> {
    max_tokens_for(&ck_config::model_catalog::catalog(cfg), model)
        .or_else(|| payload_max_tokens(&crate::payload::Rules::of(cfg), model, headers))
}

/// The configured or registered limit alone: the old path's payload rules run on the real body
/// and fill their own default.
pub(super) fn max_tokens_for(catalog: &ck_config::model_catalog::ModelCatalog, model: &str) -> Option<u64> {
    let model = base_model(model);
    let model = model.trim();
    catalog.resolve(model, || {
        crate::registry::model_providers(model)
            .iter()
            .any(|p| p.eq_ignore_ascii_case("claude"))
            .then(|| crate::registry::registered_model(model, Some("claude")))
            .flatten()
            .and_then(|info| {
                info.raw
                    .get("max_completion_tokens")
                    .and_then(serde_json::Value::as_u64)
            })
    })
}

/// The `max_tokens` the payload default rules set on an empty Claude body for `model`: the
/// fence's precheck, which cannot see the encoded body. A rule gated on body conditions may
/// pass here and not match the request; `Ctx::prepare_messages` refuses that request before
/// sending. A rule gated on the source protocol or the requested alias does not pass here.
pub(super) fn payload_max_tokens(rules: &crate::payload::Rules, model: &str, headers: &http::HeaderMap) -> Option<u64> {
    if !rules.has_defaults() {
        return None;
    }
    let model = base_model(model);
    let request = crate::payload::Request {
        target_executor: "claude",
        model: model.trim(),
        protocol: Format::Claude.as_str(),
        headers: Some(headers),
        ..Default::default()
    };
    let body = crate::payload::apply(rules, &request, b"{}".to_vec());
    serde_json::from_slice::<serde_json::Value>(&body).ok()?["max_tokens"]
        .as_u64()
        .filter(|n| *n > 0)
}

/// The destination policy for the attempt's model. The thinking budget follows the model's
/// registry `thinking` data.
pub(crate) fn capability(attempt: &Attempt<'_>) -> AnthropicCapability {
    let default_max_tokens = default_max_tokens(attempt.cfg, attempt.model, attempt.headers);
    let budget = match thinking(attempt) {
        Some(t) if t.min > 0 || t.max > 0 => Budget::Manual {
            min: u64::try_from(t.min).unwrap_or(0),
        },
        Some(t) if t.dynamic_allowed || !t.levels.is_empty() => Budget::Adaptive,
        _ => Budget::Unknown,
    };
    AnthropicCapability {
        default_max_tokens,
        budget,
    }
}

/// The attempt model's thinking support: the dispatch loop's binding, else the registry.
fn thinking(attempt: &Attempt<'_>) -> Option<crate::registry::ThinkingSupport> {
    match attempt.resolved_model {
        Some(resolved) => resolved.info.thinking.clone(),
        None => {
            let model = base_model(attempt.model);
            crate::registry::lookup_model(model.trim(), Some("claude")).and_then(|info| info.thinking)
        }
    }
}

/// Moves `output_config.effort` to the nearest level the model supports (owner ruling
/// 2026-11-15, Settled 59): the fence passes any client effort, and Messages refuses one
/// outside the model's levels.
fn snap_effort(attempt: &Attempt<'_>, mut body: Vec<u8>) -> Vec<u8> {
    let effort = crate::json::get(&body, "output_config.effort");
    if effort.kind != crate::json::Kind::String {
        return body;
    }
    let Some(levels) = thinking(attempt).map(|t| t.levels) else {
        return body;
    };
    let effort = effort.str().into_owned();
    let snapped = crate::thinking::snap_level(&effort, &levels);
    if snapped != effort {
        crate::json::set_str(&mut body, "output_config.effort", snapped);
    }
    body
}

impl ClaudeExecutor {
    pub(crate) async fn messages(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
        kimi: Option<(Delegation, &Arc<crate::kimi_replay::ReplayCache>)>,
    ) -> Result<Upstream<ClaudeIngress>, ExecError> {
        let (doc, operation) = (
            request.validated().view().document,
            request.validated().view().operation,
        );
        let facts = Facts::of(doc).map_err(encoding)?;
        // The fence refuses a streamed compaction.
        let stream = streaming(doc, facts.client_format).map_err(encoding)?;
        let cfg = scoped(attempt);
        let mut ctx = context(
            self,
            attempt,
            request,
            &cfg,
            kimi.map_or_else(Delegation::default, |(delegation, _)| delegation),
        );
        let compaction = crate::codec::anthropic::compaction::requested(request.validated().view()).unwrap_or(false);
        let replaying = kimi.is_none() && replaying(&ctx, facts.client_format, compaction);
        let (encoded, translated);
        let (original, body): (&[u8], &[u8]) = match shaped(
            &mut ctx,
            request,
            facts.client_format,
            false,
            replaying || kimi.is_some(),
        ) {
            Some(original) => {
                translated = codex_tools(original, request.client.headers);
                (original, &translated)
            }
            None => {
                // A limit only a payload default rule sets is left to the rules, which see this body.
                let default_max_tokens = max_tokens_for(&ck_config::model_catalog::catalog(attempt.cfg), attempt.model);
                encoded = encode(
                    attempt,
                    &request.validated(),
                    streams.request,
                    stream,
                    default_max_tokens,
                )?;
                (&encoded, &encoded)
            }
        };
        let usage = request.client.usage;
        // Everything below reads the encoded or client body: the request document is freed
        // before the preparation copies and the wait for the upstream.
        request.validated.release();
        let mut input = facts.client_input(&request.client, attempt, original, stream, compaction);
        // The old route's `generate`: cached turns are restored into the client's body, which is
        // then translated; the payload rules' baseline stays the unrestored translation.
        let (restored, restored_translated, kimi_translated);
        let mut sent = body;
        let mut kimi_scope = None;
        let kimi_body;
        if let Some((_, cache)) = kimi.filter(|_| !compaction) {
            let (prepared, updated) = crate::kimi_replay::prepare_contract(
                cache,
                attempt.credential,
                attempt.model,
                &request.client,
                original,
            );
            kimi_body = updated;
            if let Some(rebuilt) = &kimi_body {
                kimi_translated = codex_tools(rebuilt, request.client.headers);
                input.body = rebuilt;
                sent = &kimi_translated;
            }
            kimi_scope = Some(prepared);
        }
        let mut scope = None;
        if replaying && let Some((prepared, rebuilt)) = replay::prepare(&self.replay, &gate(&ctx), &input) {
            if let Some(rebuilt) = rebuilt {
                restored = rebuilt;
                restored_translated = codex_tools(&restored, request.client.headers);
                input.body = &restored;
                sent = &restored_translated;
            }
            scope = Some(prepared);
        }
        // As the old path: a foreign client's generation always streams upstream.
        let upstream_stream = stream || (operation == Operation::Generate && facts.client_format != Format::Claude);
        let mut prepared = ctx.prepare_messages(&input, sent, body, upstream_stream).await?;
        let mode = if prepared.stream {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let limit = stream::MAX_LINE as u64;
        let mut ingress = Ingress::new(streams.response, attempt.identity, operation, mode, limit).map_err(encoding)?;
        if kimi.is_some() && !attempt.model.trim().is_empty() {
            ingress.set_model(attempt.model.to_owned());
        }
        if ctx.upstream_model != ctx.base_model {
            usage.upstream_model(&ctx.upstream_model);
        }
        report(usage, &ctx, &input, &prepared);
        let capture = usage.capture();
        let sent = self
            .send(
                &ctx,
                &mut prepared,
                "/v1/messages",
                Some(usage),
                capture,
                scope.as_ref(),
            )
            .await;
        if prepared.recovered {
            // The final attempt, not the rejected first body, owns final-wire usage.
            report(usage, &ctx, &input, &prepared);
        }
        if prepared.recovered
            && let Some(scope) = kimi_scope.as_ref().filter(|scope| scope.applied)
        {
            scope.clear();
        }
        let raw = sent.inspect_err(|error| {
            // shouldClearKimiThinkingReplayAfterError: an upstream rejection of applied replay.
            if let Some(scope) = scope.as_ref().filter(|scope| scope.applied)
                && replay::upstream_rejects(error)
            {
                scope.clear();
            }
            if let Some(scope) = kimi_scope.as_ref().filter(|scope| scope.applied)
                && crate::kimi_replay::clears_after(error)
            {
                scope.clear();
            }
        })?;
        let (status, headers) = (raw.status, raw.headers.clone());
        let replay = match (scope, kimi_scope) {
            (Some(scope), _) => Some(ReplayScope::Claude(scope)),
            (None, Some(scope)) => Some(ReplayScope::Kimi(scope)),
            (None, None) => None,
        }
        .map(|scope| Replaying::new(scope, prepared.stream, limit as usize));
        let (body, pending) = relay(&ctx, &mut prepared, raw, usage, streams.response);
        Ok(Upstream {
            status,
            headers,
            body,
            ingress: ClaudeIngress {
                inner: ingress,
                pending,
                replay,
            },
        })
    }

    /// The upstream count on Anthropic's origin with a key, else the refusal of a destination
    /// without a token-counting endpoint.
    pub(crate) async fn count(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
        delegation: Delegation,
    ) -> Result<Counted<ClaudeIngress>, ExecError> {
        let cfg = scoped(attempt);
        let mut ctx = context(self, attempt, request, &cfg, delegation);
        let facts = Facts::of(request.validated().view().document).map_err(encoding)?;
        if !delegation.count_upstream && (ctx.api_key.trim().is_empty() || !ctx.first_party) {
            return Err(crate::pipeline::local_count_refused());
        }
        let compaction = crate::codec::anthropic::compaction::requested(request.validated().view()).unwrap_or(false);
        let replaying = replaying(&ctx, facts.client_format, compaction);
        let (encoded, translated);
        let (original, body): (&[u8], &[u8]) = match shaped(
            &mut ctx,
            request,
            facts.client_format,
            true,
            replaying || delegation.count_upstream,
        ) {
            Some(original) => {
                translated = codex_tools(original, request.client.headers);
                (original, &translated)
            }
            None => {
                encoded = encode(attempt, &request.validated(), streams.request, false, None)?;
                (&encoded, &encoded)
            }
        };
        // As for a generation: the count reads only the encoded or client body from here on.
        request.validated.release();
        let input = facts.client_input(&request.client, attempt, original, false, compaction);
        let prepared = ctx.prepare_count(&input, body, body).await?;
        self.count_upstream(&ctx, attempt, request, streams, prepared).await
    }

    /// Sends a prepared count to Anthropic's origin.
    async fn count_upstream(
        &self,
        ctx: &Ctx<'_>,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
        mut prepared: Prepared,
    ) -> Result<Counted<ClaudeIngress>, ExecError> {
        let limit = stream::MAX_LINE as u64;
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::CountTokens,
            BodyMode::Buffered,
            limit,
        )
        .map_err(encoding)?;
        let capture = request.client.usage.capture();
        let raw = self
            .send(ctx, &mut prepared, "/v1/messages/count_tokens", None, capture, None)
            .await?;
        Ok(Counted::Upstream(Upstream {
            status: raw.status,
            headers: raw.headers,
            body: recorded(body_of(raw.body), capture.clone()),
            ingress: ClaudeIngress {
                inner: ingress,
                pending: None,
                replay: None,
            },
        }))
    }
}

/// The prepared request's response body: whole native events after alias restore when the
/// upstream streams, with the completion its `message_stop` arms; a buffered cloaked body
/// collected and restored (owner ruling Q20); the bytes as read otherwise. Request logs record
/// every chunk.
fn relay(
    ctx: &Ctx<'_>,
    prepared: &mut Prepared,
    raw: RawResponse,
    usage: &UsageSink,
    response: &mut Writer,
) -> (Body, Option<Pending>) {
    let fast = ctx.first_party && prepared.fast;
    let capture = usage.capture().clone();
    let body = body_of(raw.body);
    let cloaked = ctx.wire_policy(false).0;
    if !prepared.stream && !cloaked {
        let body = recorded(body, capture).map(move |chunk| chunk.map_err(|e| fast_request_error(fast, e)));
        return (body.boxed(), None);
    }
    let pending = Pending {
        completion: ctx.completion(prepared),
        request_id: header_value(&raw.headers, "request-id"),
        message_id: Arc::default(),
    };
    let seen = pending.message_id.clone();
    let body = if prepared.stream {
        let done: stream::OnComplete = Box::new(move |message_id| *seen.lock().expect("message id") = Some(message_id));
        stream::relay(body, prepared.reverse.clone(), done, None, capture)
    } else {
        stream::collected(recorded(body, capture), response, prepared.reverse.clone(), seen)
    };
    let body = body.map(move |chunk| chunk.map_err(|e| fast_request_error(fast, e)));
    (body.boxed(), Some(pending))
}

/// The Anthropic response ingress of a Claude attempt. A streamed or buffered cloaked turn
/// records its thread aliases and session continuity only once this ingress published `done`:
/// the relay reads the message ID before the canonical ingress judges the response, which it
/// may still reject. A replayed turn is cached at the same point, from the bytes the relay
/// passed on.
pub struct ClaudeIngress {
    inner: Ingress,
    pending: Option<Pending>,
    replay: Option<Replaying>,
}

/// A replay scope waiting for the canonical verdict, with what the relay passed on so far: the
/// whole native events of a streamed body (`wrapClaudeThinkingReplayStream`), or the `content`
/// of a buffered body (`cacheClaudeThinkingReplayResponse`, which caches only that member).
struct Replaying {
    scope: ReplayScope,
    seen: Seen,
}

enum ReplayScope {
    Claude(replay::Scope),
    Kimi(crate::kimi_replay::Scope),
}

enum Seen {
    Events(crate::replay::Accumulator),
    Body(Content),
}

impl Replaying {
    /// `limit` is the response ingress's own body limit: a body over it never completes.
    fn new(scope: ReplayScope, streamed: bool, limit: usize) -> Self {
        let seen = if streamed {
            Seen::Events(crate::replay::Accumulator::default())
        } else {
            Seen::Body(Content::new(limit))
        };
        Self { scope, seen }
    }

    fn observe(&mut self, bytes: &[u8]) {
        match &mut self.seen {
            Seen::Events(accumulator) => accumulator.observe(bytes),
            Seen::Body(content) => content.observe(bytes),
        }
    }

    /// An upstream `error` event in a streamed body.
    fn upstream_error(&self) -> bool {
        matches!(&self.seen, Seen::Events(accumulator) if accumulator.upstream_error())
    }

    /// The response is complete: its content is cached.
    fn complete(self) {
        match (self.scope, self.seen) {
            (ReplayScope::Claude(scope), Seen::Events(mut accumulator)) => scope.store_events(&mut accumulator),
            (ReplayScope::Claude(scope), Seen::Body(content)) => {
                if let Some(content) = content.found {
                    scope.store_content(&content);
                }
            }
            (ReplayScope::Kimi(scope), Seen::Events(mut accumulator)) => {
                if let Some(content) = accumulator.content() {
                    scope.store(&content);
                }
            }
            (ReplayScope::Kimi(scope), Seen::Body(content)) => {
                if let Some(content) = content.found {
                    scope.store(&content);
                }
            }
        }
    }

    fn reject(self) {
        match self.scope {
            ReplayScope::Claude(scope) => scope.upstream_error(),
            ReplayScope::Kimi(scope) if scope.applied => scope.clear(),
            ReplayScope::Kimi(_) => (),
        }
    }
}
/// The raw bytes of the first top-level `content` array of a JSON body read in pieces, as
/// `gjson.GetBytes(body, "content")` reads it. Nothing else of the body is kept, so a large
/// envelope costs no memory; the array itself stops being collected past `limit`.
struct Content {
    limit: usize,
    depth: usize,
    string: bool,
    escape: bool,
    /// Expecting a top-level member name.
    name_next: bool,
    /// The top-level member name being read, while it is short enough to be `content`.
    name: Option<Vec<u8>>,
    /// Between a top-level name and its value: whether the name is `content`.
    named: Option<bool>,
    collecting: Option<Vec<u8>>,
    found: Option<Vec<u8>>,
    /// A `content` member was met (only the first counts).
    met: bool,
}

/// The longest spelling of `content` with every character escaped (`\u0063` ...).
const CONTENT_NAME_MAX: usize = 7 * 6;

impl Content {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            depth: 0,
            string: false,
            escape: false,
            name_next: false,
            name: None,
            named: None,
            collecting: None,
            found: None,
            met: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if let Some(collected) = &mut self.collecting {
                if collected.len() >= self.limit {
                    self.collecting = None;
                } else {
                    collected.push(b);
                }
            }
            if self.string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.string = false;
                    if let Some(name) = self.name.take() {
                        self.named = Some(is_content(&name));
                    }
                    continue;
                }
                if let Some(name) = &mut self.name {
                    if name.len() < CONTENT_NAME_MAX {
                        name.push(b);
                    } else {
                        self.name = None;
                        self.named = Some(false);
                    }
                }
                continue;
            }
            match b {
                b'"' => {
                    self.string = true;
                    if self.depth == 1 {
                        if std::mem::take(&mut self.name_next) {
                            self.named = Some(false);
                            self.name = Some(Vec::new());
                        } else if self.named.take() == Some(true) {
                            // A string `content`: not the array the cache reads.
                            self.met = true;
                        }
                    }
                }
                b'{' | b'[' => {
                    if self.depth == 1 && self.named.take() == Some(true) && !std::mem::replace(&mut self.met, true) {
                        self.collecting = (b == b'[').then(|| vec![b]);
                    }
                    self.depth += 1;
                    self.name_next = self.depth == 1 && b == b'{';
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 1
                        && let Some(collected) = self.collecting.take()
                    {
                        self.found = Some(collected);
                    }
                }
                b',' if self.depth == 1 => {
                    self.name_next = true;
                    self.named = None;
                }
                b':' | b' ' | b'\t' | b'\n' | b'\r' => {}
                _ => {
                    // A scalar top-level value.
                    if self.depth == 1 && self.named.take() == Some(true) {
                        self.met = true;
                    }
                }
            }
        }
    }
}

/// Whether a raw member name spells `content`, escapes decoded.
fn is_content(name: &[u8]) -> bool {
    if !name.contains(&b'\\') {
        return name == b"content";
    }
    let mut quoted = Vec::with_capacity(name.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(name);
    quoted.push(b'"');
    serde_json::from_slice::<String>(&quoted).is_ok_and(|name| name == "content")
}

/// A completion waiting for the canonical verdict; the relay sets the message ID at
/// `message_stop`, or once it collected a buffered body, before it passes the bytes on.
struct Pending {
    completion: Completion,
    request_id: String,
    message_id: Arc<Mutex<Option<String>>>,
}

impl ClaudeIngress {
    fn settle(&mut self, step: codec::Result<()>) -> codec::Result<()> {
        if self.inner.completed()
            && let Some(pending) = self.pending.take()
            && let Some(id) = pending.message_id.lock().expect("message id").take()
        {
            pending.completion.complete(&id, &pending.request_id);
        }
        if self.inner.completed() {
            if let Some(replay) = self.replay.take() {
                replay.complete();
            }
        } else if self.replay.as_ref().is_some_and(Replaying::upstream_error)
            && let Some(replay) = self.replay.take()
        {
            replay.reject();
        }
        step
    }
}

impl ResponseIngress for ClaudeIngress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        self.inner.flush_deadline()
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        let step = self.inner.flush(owner);
        self.settle(step)
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        if let Some(replay) = &mut self.replay {
            replay.observe(bytes);
        }
        let step = self.inner.advance(owner, bytes);
        self.settle(step)
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        let step = self.inner.finish(owner);
        self.settle(step)
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        self.inner.fail(owner, status, scope)
    }
}

/// Records each chunk of a body the executor passes on as read.
fn recorded(body: Body, capture: crate::exec::CaptureSink) -> Body {
    body.inspect(move |chunk| {
        if let Ok(chunk) = chunk {
            capture.record(CaptureEvent::ResponseChunk(chunk));
        }
    })
    .boxed()
}

fn body_of(body: ResponseBody) -> Body {
    match body {
        ResponseBody::Stream(body) => body,
        ResponseBody::Buffered(bytes) => futures_util::stream::once(async move { Ok(bytes) }).boxed(),
    }
}

/// The request-side facts the usage tracker reads (contract §8, G4): the body sent, for the
/// reasoning effort, and the content-free cache telemetry.
fn report(usage: &UsageSink, ctx: &Ctx<'_>, input: &Input<'_>, prepared: &Prepared) {
    if usage.enabled() {
        usage.request(Format::Claude, prepared.body.as_bytes());
    }
    if usage.wants_claude_cache()
        && let Some(telemetry) = telemetry::collect(ctx, input, prepared)
    {
        usage.claude_cache(telemetry);
    }
}

/// Go `executorForAuth`: an API-key credential runs with the config's API-key view.
fn scoped<'a>(attempt: &Attempt<'a>) -> Cow<'a, ck_config::Config> {
    if crate::registry::dynamic::auth_kind(attempt.credential) == Some("apikey") {
        attempt.cfg.for_api_key()
    } else {
        Cow::Borrowed(attempt.cfg)
    }
}

fn context<'a>(
    exec: &ClaudeExecutor,
    attempt: &Attempt<'a>,
    request: &Request<'_>,
    cfg: &ck_config::Config,
    delegation: Delegation,
) -> Ctx<'a> {
    let facts = (attempt.model, attempt.resolved_model, request.client.execution_session);
    let mut ctx = Ctx::new(exec, attempt.credential, facts, cfg, delegation);
    ctx.contract = true;
    ctx
}

/// Whether thinking replay serves this request: an Anthropic client's request, other than a
/// compaction, on a credential and model replay serves (`replay::prepare`). Replay does not
/// record a compaction's turn.
fn replaying(ctx: &Ctx<'_>, client: Format, compaction: bool) -> bool {
    client == Format::Claude && !compaction && replay::eligible(&gate(ctx))
}

/// The old route's translation of a client's Messages body (`translate::request`), before
/// the cloak renames its tools: a Codex client's integer tool parameters
/// (`normalize_codex_tool_integer_types`). The preparation sets the model itself.
fn codex_tools<'b>(original: &'b [u8], headers: &http::HeaderMap) -> Cow<'b, [u8]> {
    if crate::payload::is_codex_user_agent(headers) {
        Cow::Owned(crate::payload::normalize_codex_tool_integer_types(original, headers))
    } else {
        Cow::Borrowed(original)
    }
}

/// Contract G5. A request the cloak or the Claude Code identity shapes is prepared as the old
/// route prepares it, so this clears `ctx.contract`; for an Anthropic client it returns the
/// client's own body, which detection, session identity and the cloak read. A foreign
/// client's shaped request is prepared from its encoded Messages body. A request thinking
/// replay serves (`replay`) is prepared the same way. `None` for any other request, which goes
/// upstream as the fence accepted it.
fn shaped<'r>(
    ctx: &mut Ctx<'_>,
    request: &Request<'r>,
    client: Format,
    count_tokens: bool,
    replay: bool,
) -> Option<&'r [u8]> {
    let (headers, original) = (request.client.headers, request.client.original);
    let anthropic = client == Format::Claude;
    // Confirmation needs the `x-app` header, so a request without a Claude Code header
    // signal skips the body scan.
    let confirmed = anthropic
        && detect::claude_code_signals(headers)
        && detect::detect(headers, &super::utf8(original), count_tokens, &ctx.settings).confirmed;
    if !confirmed && !ctx.may_cloak() && !replay {
        return None;
    }
    ctx.contract = false;
    anthropic.then_some(original)
}

fn gate<'a>(ctx: &'a Ctx<'_>) -> replay::Gate<'a> {
    replay::Gate {
        credential: ctx.credential,
        api_key: &ctx.api_key,
        base_url: ctx
            .credential
            .attributes
            .get("base_url")
            .map(String::as_str)
            .unwrap_or_default(),
        base_model: &ctx.base_model,
        is_compat: ctx.is_compat,
        oauth_token: ctx.oauth_token,
    }
}

/// What the pipeline reads from the fenced document besides the encoded body.
struct Facts {
    requested_model: String,
    client_format: Format,
}

impl Facts {
    fn of(doc: &Document) -> codec::Result<Self> {
        let root = doc.root();
        let mut requested_model = String::new();
        let mut chars = doc.chars(doc.required(root, "model")?)?;
        while let Some(c) = chars.next_scalar()? {
            requested_model.push(c);
        }
        let protocol = doc.required(doc.required(root, "x_ck")?, "original_protocol")?;
        let mut client_format = None;
        for (name, format) in [
            ("chat", Format::OpenAI),
            ("responses", Format::OpenAIResponse),
            ("anthropic", Format::Claude),
            ("gemini", Format::Gemini),
        ] {
            if doc.string_is(protocol, name)? {
                client_format = Some(format);
            }
        }
        Ok(Self {
            requested_model,
            client_format: client_format.ok_or(codec::Error::Schema)?,
        })
    }

    /// The request input the preparation reads: `body` stands for both the client body and the
    /// translated one. It holds only client facts, so the caller may release the document first.
    fn client_input<'a>(
        &'a self,
        client: &'a Client<'_>,
        attempt: &'a Attempt<'_>,
        body: &'a [u8],
        stream: bool,
        compaction: bool,
    ) -> Input<'a> {
        Input {
            headers: client.headers,
            original_body: body,
            body,
            source_format: Format::Claude,
            client_format: self.client_format,
            transformed: false,
            model: attempt.model,
            requested_model: &self.requested_model,
            request_path: client.route,
            principal: &client.caller.principal,
            session: client.session,
            derived_session: client.derived_session,
            execution_session: client.execution_session,
            stream,
            compaction,
        }
    }
}

/// Whether the upstream streams: as the client's `stream` member says. A Gemini client
/// states it only in its route, which the request handle does not carry, so it streams.
fn streaming(doc: &Document, client: Format) -> codec::Result<bool> {
    match doc.member(doc.root(), "stream")? {
        Some(node) => Ok(matches!(doc.node(node)?.value, Value::Bool(true))),
        None => Ok(client == Format::Gemini),
    }
}

/// Encodes `request` into the request stream's scratch and copies it out as the upload with
/// its effort snapped; the pipeline edits the Messages body as text.
fn encode(
    attempt: &Attempt<'_>,
    request: &ValidatedRequest<'_>,
    owner: &mut Writer,
    upstream_stream: bool,
    default_max_tokens: Option<u64>,
) -> Result<Vec<u8>, ExecError> {
    let egress = Egress {
        destination: request.destination(),
        upstream_stream,
        default_max_tokens,
    };
    Ok(snap_effort(
        attempt,
        copy(&egress.encode(request, owner).map_err(encoding)?)?,
    ))
}

fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A codec failure after the fence: storage per contract §9, anything else a gateway defect.
fn encoding(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_)) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        codec::Error::Storage(ck_stream::Error::Gone) => ExecError::local(410, FailureScope::Request, "stream.gone"),
        error => ExecError::local(500, FailureScope::Request, format!("request encoding failed: {error}")),
    }
}

#[cfg(test)]
mod content_tests {
    use super::Content;

    /// `body` fed to [`Content`] `step` bytes at a time, with a `limit`.
    fn found(body: &str, step: usize, limit: usize) -> Option<String> {
        let mut content = Content::new(limit);
        for piece in body.as_bytes().chunks(step) {
            content.observe(piece);
        }
        content.found.map(|c| String::from_utf8(c).unwrap())
    }

    #[test]
    fn reads_the_top_level_content_array_as_sent() {
        let body = r#" {"id":"m","content" : [ {"type":"text","text":"a \"]\" [ {"} ] ,"usage":{"content":[1]}}"#;
        for step in [1, 3, body.len()] {
            assert_eq!(
                found(body, step, 1 << 20).as_deref(),
                Some(r#"[ {"type":"text","text":"a \"]\" [ {"} ]"#)
            );
        }
    }

    #[test]
    fn a_nested_or_later_content_is_not_the_message_content() {
        // Only the first top-level `content` counts, as gjson reads it.
        assert_eq!(
            found(r#"{"usage":{"content":[1]},"x":[{"content":[2]}]}"#, 1, 1 << 20),
            None
        );
        assert_eq!(found(r#"{"content":"text","content":[1]}"#, 2, 1 << 20), None);
        assert_eq!(found(r#"{"content":null,"content":[1]}"#, 2, 1 << 20), None);
        assert_eq!(
            found(r#"{"content":[1],"content":[2]}"#, 2, 1 << 20).as_deref(),
            Some("[1]")
        );
    }

    #[test]
    fn an_escaped_member_name_is_read_decoded() {
        let body = r#"{"\u0063ont\u0065nt":[1],"contents":[2]}"#;
        assert_eq!(found(body, 1, 1 << 20).as_deref(), Some("[1]"));
        assert_eq!(found(r#"{"contents":[2],"conten":[3]}"#, 1, 1 << 20), None);
    }

    #[test]
    fn content_past_the_limit_is_dropped() {
        let body = r#"{"content":[1,2,3]}"#;
        assert_eq!(found(body, 1, 7).as_deref(), Some("[1,2,3]"));
        assert_eq!(found(body, 1, 6), None);
    }
}
