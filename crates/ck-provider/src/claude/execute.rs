//! The Claude executor over the internal stream: Messages
//! generation, count_tokens and compaction through the Anthropic codecs.
//!
//! The upload is the Anthropic request egress of the attempt's fence. The pipeline in
//! `claude.rs` prepares it as it prepares a Claude client's body: cloak, identity, cache
//! policy, betas and headers. The response reaches
//! `anthropic::response::Ingress` chunk by chunk. A compact is Anthropic's native compaction
//! (owner ruling): a buffered Messages call with `"compaction":{"type":"summarize"}`
//! and the compaction beta, whose one signed block later requests replay unchanged.
//!
//! An Anthropic request the OAuth cloak or the Claude Code identity shapes is
//! prepared from the client's own body ([`crate::types::Client::original`]), because
//! detection reads the client's member order and `cch` signs the bytes the cloak built from
//! them. The fence still validates it first.
//!
//! Thinking replay: an Anthropic client's request on a credential and model replay serves is
//! prepared the same way, so the sanitizing and thinking recovery apply. Its
//! cached turns are restored into the client's body before preparation, and the response is
//! cached only once the canonical ingress published `done` ([`ClaudeIngress`]).

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use crate::codec::anthropic::request::{AnthropicCapability, Budget, Egress, Sampling};
use crate::codec::anthropic::response::Ingress;
use crate::codec::document::Document;
use crate::codec::{self, BodyMode, Operation, RequestEgress, ResponseIngress, ValidatedRequest};
use crate::exec::{CaptureEvent, ExecError, ResponseBody, UsageSink, encoding, streaming};
use crate::format::Format;
use ck_config::Config;
use ck_stream::Writer;
use futures_util::StreamExt;

use super::{
    ClaudeExecutor, Completion, Ctx, Delegation, Input, Prepared, RawResponse, base_model, detect, fast_request_error,
    header_value, replay, stream, telemetry,
};
use crate::types::{Attempt, Body, Client, Counted, Execute, Request, Streams, Upstream};

mod ingress;
pub use ingress::ClaudeIngress;
use ingress::{Pending, ReplayScope, Replaying};
mod facts;
use facts::{Facts, encode};

mod count;
mod generate;
mod parameters;
use generate::{replaying_of, response_ingress, upload};

/// The capability key of the Anthropic Messages API.
pub const DESTINATION: &str = "anthropic";

impl Execute for ClaudeExecutor {
    type Capability = AnthropicCapability;
    type Ingress = ClaudeIngress;

    fn capability(&self, attempt: &Attempt<'_>) -> AnthropicCapability {
        let base = attempt
            .credential
            .attributes
            .get("base_url")
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.base_url);
        endpoint_capability(attempt, base, &super::Settings::from_config(attempt.cfg))
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<ClaudeIngress>, ExecError> {
        // Boxed: a request future of about 10 KB inline in every caller's state overflowed a
        // 2 MiB worker stack in debug builds.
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
/// the `max_completion_tokens` of the model a Claude credential registered, else the catalog's
/// for a Claude model, else the value a `requests.payload.default` rule sets for this model.
/// `None` makes the fence refuse such a request, so the scheduler skips this candidate instead
/// of sending a guessed value (owner ruling).
fn default_max_tokens(cfg: &Config, model: &str, headers: &http::HeaderMap) -> Option<u64> {
    known_max_tokens(cfg, model).or_else(|| payload_max_tokens(&crate::payload::Rules::of(cfg), model, headers))
}

/// [`default_max_tokens`] without the payload rules, which see the encoded body themselves.
fn known_max_tokens(cfg: &Config, model: &str) -> Option<u64> {
    max_tokens_for(&ck_config::model_catalog::catalog(cfg), model).or_else(|| {
        crate::registry::pinned()
            .lookup(base_model(model).trim())
            .filter(|info| info.kind == "claude")
            .and_then(max_completion_tokens)
    })
}

/// The configured or registered limit alone: the payload rules run on the real body and fill
/// their own default.
pub(super) fn max_tokens_for(catalog: &ck_config::model_catalog::ModelCatalog, model: &str) -> Option<u64> {
    let model = base_model(model);
    let model = model.trim();
    catalog.resolve(model, || {
        crate::registry::registered_model(model, Some("claude"))
            .as_ref()
            .and_then(max_completion_tokens)
    })
}

fn max_completion_tokens(info: &crate::registry::ModelInfo) -> Option<u64> {
    info.raw.get("max_completion_tokens")?.as_u64()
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
    let body = crate::payload::apply(rules, &request, b"{}".to_vec()).ok()?;
    serde_json::from_slice::<serde_json::Value>(&body).ok()?["max_tokens"]
        .as_u64()
        .filter(|n| *n > 0)
}

/// The catalog describes the model, not the tools hosted by a compatible endpoint.
fn endpoint_capability(attempt: &Attempt<'_>, base: &str, settings: &super::Settings) -> AnthropicCapability {
    let mut policy = capability(attempt);
    policy.web_search = crate::tokens::first_party(base)
        || policy.web_search
            && super::compatible_native_tools(settings, attempt.credential, base.trim_end_matches('/'));
    policy
}

/// The destination policy for the attempt's model. The thinking budget follows the model's
/// registry `thinking` data.
pub(crate) fn capability(attempt: &Attempt<'_>) -> AnthropicCapability {
    let default_max_tokens = default_max_tokens(attempt.cfg, attempt.model, attempt.headers);
    let fallback;
    let model = match attempt.resolved_model {
        Some(resolved) => Some(&resolved.info),
        None => {
            fallback = crate::registry::lookup_model(base_model(attempt.model).trim(), Some("claude"));
            fallback.as_ref()
        }
    };
    let budget = model.map(|info| info.thinking.clone());
    let web_search = model.is_some_and(|info| {
        info.native_web_search()
            .or_else(|| info.raw.get("supports_web_search").and_then(serde_json::Value::as_bool))
            == Some(true)
    });
    AnthropicCapability {
        default_max_tokens,
        budget: match budget {
            Some(Some(support)) => Budget::Supported {
                support: Arc::new(support),
                convert_native_effort: false,
            },
            Some(None) => Budget::Unsupported,
            None => Budget::Unknown,
        },
        count_fragments: false,
        sampling: None,
        web_search,
    }
}

/// Moves `output_config.effort` to the nearest level the model supports (owner ruling
/// 2026-11-15): the fence passes any client effort, and Messages refuses one
/// outside the model's levels.
fn snap_effort(policy: &Budget, mut body: Vec<u8>) -> Vec<u8> {
    let effort = crate::json::get(&body, "output_config.effort");
    if effort.kind != crate::json::Kind::String {
        return body;
    }
    let Budget::Supported { support, .. } = policy else {
        return body;
    };
    let effort = effort.str().into_owned();
    let snapped = crate::thinking::snap_level(&effort, &support.levels);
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
        let tools = codec::anthropic::request_tools::client_tools(doc).map_err(encoding)?;
        // The fence refuses a streamed compaction.
        let stream = streaming(doc).map_err(encoding)?;
        let mut ctx = context(
            self,
            attempt,
            request,
            kimi.map_or_else(Delegation::default, |(delegation, _)| delegation),
        );
        let compaction = crate::codec::anthropic::compaction::requested(request.validated().view()).unwrap_or(false);
        let replaying = kimi.is_none() && replaying(&ctx, facts.client_format, compaction);
        let shape = shaped(
            &mut ctx,
            request,
            facts.client_format,
            false,
            replaying || kimi.is_some(),
        );
        let (original, translated) = upload(shape, attempt, request, streams.request, stream)?;
        let original: &[u8] = &original;
        let body = translated.as_deref().unwrap_or(original);
        let usage = request.client.usage;
        // Everything below reads the encoded or client body: the request document is freed
        // before the preparation copies and the wait for the upstream.
        request.validated.release();
        let mut input = facts.client_input(&request.client, attempt, original, stream, compaction);
        let cache = kimi.filter(|_| !compaction).map(|(_, cache)| cache);
        let (rebuilt, scope, kimi_scope) = self.restore(&ctx, attempt, &request.client, &input, cache, replaying);
        let rebuilt_translated;
        let mut sent = body;
        if let Some(rebuilt) = &rebuilt {
            rebuilt_translated = codex_tools(rebuilt, request.client.headers);
            input.body = rebuilt;
            sent = &rebuilt_translated;
        }
        // A foreign client's generation always streams upstream.
        let upstream_stream = stream || (operation == Operation::Generate && facts.client_format != Format::Claude);
        let mut prepared = ctx.prepare_messages(&input, sent, body, upstream_stream).await?;
        let ingress =
            response_ingress(attempt, streams.response, operation, prepared.stream, kimi.is_some())?.with_tools(tools);
        if ctx.upstream_model != ctx.base_model {
            usage.upstream_model(&ctx.upstream_model);
        }
        let raw = self
            .send_prepared(&ctx, &mut prepared, &input, usage, scope.as_ref(), kimi_scope.as_ref())
            .await?;
        // A stream that carries no usage is not a measured one.
        if prepared.stream && operation == Operation::Generate {
            usage.usage_required();
        }
        let (status, headers) = (raw.status, raw.headers.clone());
        let replay = replaying_of(scope, kimi_scope, prepared.stream);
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
}

/// The prepared request's response body: whole native events after alias restore when the
/// upstream streams, with the completion its `message_stop` arms; a buffered cloaked body
/// collected and restored (owner ruling); the bytes as read otherwise. Request logs record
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
        stream::relay(body, prepared.reverse.clone(), done, capture)
    } else {
        stream::collected(recorded(body, capture), response, prepared.reverse.clone(), seen)
    };
    let body = body.map(move |chunk| chunk.map_err(|e| fast_request_error(fast, e)));
    (body.boxed(), Some(pending))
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

/// The request-side facts the usage tracker reads: the body sent, for the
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

fn context<'a>(exec: &ClaudeExecutor, attempt: &Attempt<'a>, request: &Request<'a>, delegation: Delegation) -> Ctx<'a> {
    let facts = (attempt.model, attempt.resolved_model, request.client.execution_session);
    let mut ctx = Ctx::new(exec, attempt.credential, facts, attempt.cfg, delegation);
    ctx.contract = true;
    ctx.resend = request.resend;
    ctx
}

/// Whether thinking replay serves this request: an Anthropic client's request, other than a
/// compaction, on a credential and model replay serves (`replay::prepare`). Replay does not
/// record a compaction's turn.
fn replaying(ctx: &Ctx<'_>, client: Format, compaction: bool) -> bool {
    client == Format::Claude && !compaction && replay::eligible(&gate(ctx))
}

/// A Codex client's integer tool parameters (`normalize_codex_tool_integer_types`), normalized
/// before the cloak renames its tools. The preparation sets the model itself.
fn codex_tools<'b>(original: &'b [u8], headers: &http::HeaderMap) -> Cow<'b, [u8]> {
    if crate::payload::is_codex_user_agent(headers) {
        Cow::Owned(crate::payload::normalize_codex_tool_integer_types(original, headers))
    } else {
        Cow::Borrowed(original)
    }
}

/// A request the cloak or the Claude Code identity shapes runs the content normalizers, so
/// this clears `ctx.contract`; for an Anthropic client it returns the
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
    let confirmed = anthropic && confirmed_client(headers, original, count_tokens, ctx);
    if !confirmed && !ctx.may_cloak() && !replay {
        return None;
    }
    ctx.contract = false;
    anthropic.then_some(original)
}

fn confirmed_client(headers: &http::HeaderMap, original: &[u8], count: bool, ctx: &Ctx<'_>) -> bool {
    // Without a client header signal there is no need to scan the body.
    detect::claude_code_signals(headers)
        && detect::detect(headers, &super::utf8(original), count, &ctx.settings).confirmed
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
