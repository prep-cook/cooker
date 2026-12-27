//! Translation between the clients' wire formats and Antigravity's (internal/translator,
//! sdk/translator), and the helpers other codecs share with it.
//!
//! The Antigravity executor calls [`translate_request`] (sdk/translator's TranslateRequest:
//! the registered pair wrapped in the summary pipeline) and [`pair`] or
//! [`stream_translator`] for the response transforms of `(client format, upstream format)`.
//!
//! Contract for every pair:
//! - `request` turns a client body into an upstream body (the bare Go converter; use
//!   [`translate_request`] for the registry wrapper).
//! - `non_stream` turns one buffered upstream body into one client body. The input may
//!   be buffered SSE when the executor streamed upstream for a non-streaming client.
//! - [`stream_translator`] builds request-local state that turns upstream events into zero
//!   or more client events, then flushes on `finish`. Output bytes are framed the way the
//!   client's Go route handler writes them ([`stream::frame`]).
//! - [`token_count`] renders an upstream token count in the client's shape (Go's
//!   TokenCount).
//!
//! JSON is read and edited with `crate::json`, a byte-exact port of the gjson/sjson
//! behaviour Go's translators depend on, so malformed bytes, coercions and escaping
//! match Go.

/// One Go registration (`translator.Register`). Request and non-stream transforms run
/// deeply nested inputs (the body and, for responses, both requests the translator reads)
/// on a stack sized for them ([`deep_stack`]); streams get the same protection in
/// [`stream::framed`], over everything they have read.
macro_rules! registered {
    (request: $request:expr, non_stream: $non_stream:expr, go_stream: $go_stream:expr, token_count: $token_count:expr $(,)?) => {
        $crate::xlate::Registered {
            pair: $crate::xlate::Pair {
                request: |ctx, body| {
                    let request: $crate::xlate::RequestFn = $request;
                    $crate::xlate::deep_stack($crate::xlate::levels(&[body]), || request(ctx, body))
                },
                non_stream: |ctx, body| {
                    let non_stream: $crate::xlate::NonStreamFn = $non_stream;
                    let levels = $crate::xlate::levels(&[body, ctx.original_request, ctx.translated_request]);
                    $crate::xlate::deep_stack(levels, || non_stream(ctx, body))
                },
            },
            token_count: $token_count,
            go_stream: $go_stream,
        }
    };
}

mod antigravity_chat;
mod antigravity_chat_response;
mod antigravity_claude;
mod antigravity_claude_response;
mod antigravity_gemini;
mod antigravity_gemini_contents;
pub(crate) use antigravity_gemini::translate_count as translate_antigravity_count;
mod antigravity_responses;
pub(crate) mod antigravity_support;
pub(crate) mod apply_patch;
pub mod apply_patch_responses;
mod common;
mod gemini_web_search;
mod mime;
mod replay_cache;
pub(crate) mod responses_tools;
pub mod sse;
pub mod stream;

/// translatorcommon.UserRun, for executors that refuse an emptied user turn (Devin).
pub use common::UserRun;
pub(crate) use common::parse_rfc3339_strict;
pub use replay_cache::set_signature_cache_config as set_antigravity_signature_cache_config;

/// util.GeminiClaudeToolUseID: the Claude-facing provenance ID of a native Gemini call,
/// which the Antigravity executor's replay ledger resolves back.
pub fn gemini_claude_tool_use_id(call_id: &[u8], name: &[u8], args: &[u8]) -> Vec<u8> {
    antigravity_claude_response::gemini_claude_tool_use_id(call_id, name, args)
}

/// util.SanitizedFunctionNameMap, for executors that key tool schemas like Go.
pub fn sanitized_function_name_map(raw: &[u8]) -> std::collections::HashMap<Vec<u8>, Vec<u8>> {
    responses_tools::sanitized_function_name_map(raw)
}

/// util.MapSanitizedFunctionName.
pub fn map_sanitized_function_name(map: &std::collections::HashMap<Vec<u8>, Vec<u8>>, name: &[u8]) -> Vec<u8> {
    responses_tools::map_sanitized_function_name(map, name)
}

/// StripInvalidGeminiSignatureThinkingBlocks (internal/translator/antigravity/claude):
/// the Antigravity executor's cleanup of Claude requests for Gemini-family models.
pub fn strip_invalid_gemini_signature_thinking_blocks(payload: &[u8]) -> Vec<u8> {
    antigravity_claude::strip_invalid_gemini_signature_thinking_blocks(payload)
}

/// A buffered answer reports the usage its stream reports: the usage in `answer`, which a
/// pair made of `upstream` for `client`, becomes the counts the upstream sent. Only the
/// Claude pair's buffered usage differs from its stream's.
pub(crate) fn report_buffered_usage(client: Format, answer: &mut Vec<u8>, upstream: &[u8]) {
    if client == Format::Claude {
        antigravity_claude_response::report_usage(answer, upstream);
    }
}

use crate::format::Format;
use bytes::Bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Request-scoped inputs available to request transforms.
pub struct RequestCtx<'a> {
    pub model: &'a str,
}

/// Request-scoped inputs available to response transforms.
pub struct ResponseCtx<'a> {
    pub model: &'a str,
    pub original_request: &'a [u8],
    /// Empty from the Antigravity executor for a pair that reads none of it: a translator
    /// that starts reading it is added to that executor's `reads_translated`.
    pub translated_request: &'a [u8],
}

pub trait StreamTranslator: Send {
    /// One complete upstream event in, zero or more complete client events out.
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, Error>;
    /// Upstream ended cleanly; emit any closing events.
    fn finish(&mut self) -> Result<Vec<Bytes>, Error>;
    /// Before a terminal error is written to a Responses client: the client-side frame
    /// still being joined, if it is complete enough to send (Go's responsesSSEFramer.Flush).
    /// Other clients have nothing pending.
    fn flush_frames(&mut self) -> Vec<Bytes> {
        vec![]
    }
    /// Go's apply_patch tool-input contract (`ToolInputError`): the upstream sent an
    /// invalid or conflicting `apply_patch` call. Check after every `event`: write that
    /// event's frames (they end in `response.failed`), then end the stream with HTTP 502
    /// and [`APPLY_PATCH_UPSTREAM_ERROR`], as helps.StopApplyPatchStream does.
    fn tool_input_failed(&self) -> bool {
        false
    }
    /// Go's `FinalizeToolInput` (helps.EndApplyPatchStream): call when the upstream
    /// transport ends, before any synthetic terminator (`[DONE]`) or `finish`. A stream that
    /// declared `apply_patch` and ended without its terminator yields `response.failed`;
    /// then check [`Self::tool_input_failed`].
    fn finalize_tool_input(&mut self) -> Vec<Bytes> {
        vec![]
    }
}

/// helps.ApplyPatchUpstreamErrorMessage: the 502 message executors return when a
/// translator rejects upstream apply_patch input (a `non_stream` error carries it too).
pub const APPLY_PATCH_UPSTREAM_ERROR: &str = apply_patch::UPSTREAM_ERROR_MESSAGE;

pub type RequestFn = fn(ctx: &RequestCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error>;
pub type NonStreamFn = fn(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error>;
/// Go's `TokenCount(ctx, count)`: an input-token count in the client's response shape.
pub type TokenCountFn = fn(count: i64) -> Vec<u8>;
#[doc(hidden)]
pub type GoStreamFn = fn(ctx: &ResponseCtx<'_>) -> Box<dyn stream::GoStream>;

pub struct Pair {
    pub request: RequestFn,
    pub non_stream: NonStreamFn,
}

/// One Go registration: the public transforms plus what [`token_count`] and
/// [`go_stream`] expose.
pub(crate) struct Registered {
    pub pair: Pair,
    pub token_count: Option<TokenCountFn>,
    pub go_stream: GoStreamFn,
}

fn registered(client: Format, upstream: Format) -> Option<&'static Registered> {
    match (client, upstream) {
        (Format::Gemini, Format::Antigravity) => Some(&antigravity_gemini::PAIR),
        (Format::OpenAI, Format::Antigravity) => Some(&antigravity_chat::PAIR),
        (Format::OpenAIResponse, Format::Antigravity) => Some(&antigravity_responses::PAIR),
        (Format::Claude, Format::Antigravity) => Some(&antigravity_claude::PAIR),
        _ => None,
    }
}

/// Transforms for a client format talking to an upstream format, or `None` when the
/// pair is not registered.
pub fn pair(client: Format, upstream: Format) -> Option<&'static Pair> {
    registered(client, upstream).map(|r| &r.pair)
}

/// Go's TokenCount for the pair: renders an upstream input-token count in the client's
/// shape. `None` when Go registers none (the upstream body is then returned as is).
pub fn token_count(client: Format, upstream: Format) -> Option<TokenCountFn> {
    registered(client, upstream).and_then(|r| r.token_count)
}

/// The pair's stream translator; each event is one Go translator call, newlines included,
/// as Go's Antigravity executor passes every payload. `None` when the pair is not
/// registered.
pub fn stream_translator(client: Format, upstream: Format, ctx: &ResponseCtx<'_>) -> Option<Box<dyn StreamTranslator>> {
    registered(client, upstream).map(|r| {
        stream::framed(
            client,
            (r.go_stream)(ctx),
            levels(&[ctx.original_request, ctx.translated_request]),
        )
    })
}

/// The Go-shaped line translator behind [`stream_translator`], for golden tests.
#[doc(hidden)]
pub fn go_stream(client: Format, upstream: Format) -> Option<GoStreamFn> {
    registered(client, upstream).map(|r| r.go_stream)
}

/// sdk/translator TranslateRequest: the pair runs between summary extraction (from the
/// client body) and summary application (to the upstream body).
pub fn translate_request(
    client: Format,
    upstream: Format,
    ctx: &RequestCtx<'_>,
    body: &[u8],
) -> Result<Vec<u8>, Error> {
    let Some(pair) = pair(client, upstream) else {
        return Err(Error(format!(
            "no translator from {} to {}",
            client.as_str(),
            upstream.as_str()
        )));
    };
    translate_registered(client, upstream, ctx, body, |body| (pair.request)(ctx, body))
}

/// The registered branch of Go `TranslateRequestEnvelope`.
fn translate_registered(
    client: Format,
    upstream: Format,
    ctx: &RequestCtx<'_>,
    body: &[u8],
    native: impl FnOnce(&[u8]) -> Result<Vec<u8>, Error> + Send,
) -> Result<Vec<u8>, Error> {
    deep_stack(levels(&[body]), || {
        let summary = crate::thinking::extract_translated_summary_config(body, client.as_str(), upstream.as_str());
        let out = native(body)?;
        Ok(crate::thinking::apply_summary_config_for_model(
            &out,
            upstream.as_str(),
            ctx.model,
            summary,
        ))
    })
}

/// sdk/translator TranslateRequestEnvelope: [`translate_request`] with the request-scoped
/// model info Go's executors put in the envelope (`ResolvedModelInfo` of the selected
/// credential). Only pairs Go registers with RegisterRequestEnvelope read it: OpenAI
/// Responses -> Antigravity, whose native web-search capability decides between a
/// dedicated web-search request and a normal one.
pub fn translate_request_envelope(
    client: Format,
    upstream: Format,
    ctx: &RequestCtx<'_>,
    body: &[u8],
    model_info: Option<&crate::registry::ModelInfo>,
) -> Result<Vec<u8>, Error> {
    if (client, upstream) != (Format::OpenAIResponse, Format::Antigravity) {
        return translate_request(client, upstream, ctx, body);
    }
    translate_registered(client, upstream, ctx, body, |body| {
        antigravity_responses::request_envelope(ctx, body, model_info)
    })
}

/// sdk/translator TranslateTokenCount: the pair's token-count shape, or the upstream body
/// unchanged when the pair registers none.
pub fn translate_token_count(client: Format, upstream: Format, count: i64, body: &[u8]) -> Vec<u8> {
    match token_count(client, upstream) {
        Some(render) => render(count),
        None => body.to_vec(),
    }
}

/// Bracket nesting Go's recursive JSON walkers may go through after reading some bytes:
/// the deepest nesting outside strings, and every bracket opened inside a string (JSON
/// text, such as tool arguments, that a translator may parse, or accumulate from stream
/// deltas and parse later). Counting string brackets without closing them keeps the bound
/// sound for any split, and string brackets written as `\u005b`/`\u007b` count too (text
/// escaped twice, JSON inside a string inside a string, is not decoded); a body with
/// much code in its strings over-counts and just runs on a larger stack. Fed in pieces,
/// it covers what a stream retains.
#[derive(Default)]
pub(crate) struct Depth {
    depth: usize,
    max: usize,
    string_opens: usize,
    in_string: bool,
    escaped: bool,
    /// Inside a `\u` escape: (hex digits read, value so far).
    unicode: Option<(u8, u32)>,
}

impl Depth {
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        for &c in bytes {
            if self.in_string {
                if let Some((digits, value)) = self.unicode {
                    if let Some(d) = (c as char).to_digit(16) {
                        let value = value * 16 + d;
                        self.unicode = (digits < 3).then_some((digits + 1, value));
                        if digits == 3 && (value == u32::from(b'[') || value == u32::from(b'{')) {
                            self.string_opens += 1;
                        }
                        continue;
                    }
                    self.unicode = None;
                }
                if self.escaped {
                    self.escaped = false;
                    if c == b'u' {
                        self.unicode = Some((0, 0));
                    }
                } else if c == b'\\' {
                    self.escaped = true;
                } else if c == b'"' {
                    self.in_string = false;
                } else if c == b'{' || c == b'[' {
                    self.string_opens += 1;
                }
                continue;
            }
            match c {
                b'"' => self.in_string = true,
                b'{' | b'[' => {
                    self.depth += 1;
                    self.max = self.max.max(self.depth);
                }
                b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    pub(crate) fn levels(&self) -> usize {
        self.max.max(self.string_opens)
    }
}

/// The largest [`Depth::levels`] of separately scanned bodies.
pub(crate) fn levels(bodies: &[&[u8]]) -> usize {
    bodies
        .iter()
        .map(|body| {
            let mut depth = Depth::default();
            depth.feed(body);
            depth.levels()
        })
        .max()
        .unwrap_or(0)
}

/// Runs `f` on a thread with a stack sized for `levels` of nesting when that exceeds what
/// a caller's stack (a 2 MiB async worker) safely holds. Go's JSON walkers recurse per
/// nesting level on growable stacks (up to 1 GiB); the ported walkers recurse too, so
/// deep data would otherwise overflow a native stack and abort the process. A stack that
/// cannot be reserved (memory limits on a small host) is an error, not a panic.
// ponytail: the stack is sized from a measured per-level cost of the deepest walkers
// (under 2 KiB in debug builds, which use more stack than release; 4x margin), clamped
// to Go's 1 GiB maximum. Once a stream's strings have held more than 256 brackets (code
// in text deltas), each later event runs on a new thread (about 32 us measured); a
// per-stream worker thread would remove that cost if it ever matters.
pub(crate) fn deep_stack<T: Send>(levels: usize, f: impl FnOnce() -> Result<T, Error> + Send) -> Result<T, Error> {
    const DEEP: usize = 256;
    const PER_LEVEL: usize = 8 << 10;
    const MIN_STACK: usize = 8 << 20;
    thread_local! {
        static ON_DEEP_STACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if ON_DEEP_STACK.with(std::cell::Cell::get) || levels <= DEEP {
        return f();
    }
    #[cfg(test)]
    if FAIL_SPAWN.with(std::cell::Cell::get) {
        return Err(Error("translator: test stack reservation failure".into()));
    }
    let size = levels.saturating_mul(PER_LEVEL).clamp(MIN_STACK, 1 << 30);
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new().stack_size(size).spawn_scoped(scope, || {
            ON_DEEP_STACK.with(|flag| flag.set(true));
            f()
        });
        match worker {
            Ok(handle) => handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Err(e) => Err(Error(format!(
                "translator: cannot reserve a {size}-byte stack for JSON nested {levels} levels deep: {e}"
            ))),
        }
    })
}

#[cfg(test)]
thread_local! {
    /// Makes [`deep_stack`] fail as if its stack could not be reserved.
    pub(crate) static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod go_helper_tests;

#[cfg(test)]
mod depth_tests {
    use super::{Depth, levels};

    #[test]
    fn depth_counts_string_brackets_written_as_escapes() {
        // Bare JSON strings: no structural nesting, so the count is the string brackets.
        assert_eq!(levels(&[br#""\u005b\u005B\u007b x[""#]), 4);
        assert_eq!(
            levels(&[br#""\\u005b \u005c \u005bz""#]),
            1,
            "escaped backslash, other escapes"
        );
        assert_eq!(levels(&[br#""\u05b \u00""#]), 0, "malformed escapes");
        assert_eq!(levels(&[br#""\"[""#]), 1, "escaped quote stays in the string");
        // A stream's escapes split anywhere still count.
        let body = format!(r#""{}""#, r"\u005b".repeat(300));
        let mut depth = Depth::default();
        for piece in body.as_bytes().chunks(3) {
            depth.feed(piece);
        }
        assert_eq!(depth.levels(), 300);
        assert_eq!(levels(&[b"[[[[]]]", br#"{"a":"]]]"}"#]), 4, "the deepest body");
    }
}
