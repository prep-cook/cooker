//! Go's own Claude executor tests, replayed end to end. record.py records every
//! `Execute`, `ExecuteStream` and `CountTokens` call Go's tests make on a
//! `*ClaudeExecutor`: the config, credential, request and context inputs, every upstream
//! exchange (request as sent, response as read) and the result. Here the same inputs go
//! through the Rust executor against a local upstream that answers with Go's recorded
//! responses (plain HTTP for Go's test servers, TLS with a throwaway CA for the
//! Anthropic hosts Go's tests intercepted); what Rust sends and returns is compared
//! with what Go sent and returned. Nothing leaves loopback.

use ck_config::gostr::GoStr;
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use crate::credential::{Credential, Source};
use crate::exec::{Caller, ExecError, ExecRequest, Operation, ResolvedModel, ResolvedSource, ResponseBody};
use crate::format::Format;
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::ClaudeExecutor;

mod upstream;
use upstream::{Answer, End, Reply, Upstream, bytes, header_pairs};
mod compare;
use compare::{
    Masker, Outcome, format, go_error, ids, relocate, relocate_json, resolved, rust_error, text, unframe_chat,
};
mod inputs;
use inputs::{intercepted_hosts, recorded_credential, recorded_request, replies, sends_as_cooker};
mod verdict;
use verdict::{compare_masked, go_outcome, rust_outcome, sent_exchanges};

/// Owner ruling: Go's Chat and Gemini to Claude translators send a guessed `max_tokens`
/// (32000, 64000 or the pinned model's) when the `client` body sets no limit; Rust sends the
/// `model-catalog` default, the registered limit or a payload default rule's, else none.
pub(crate) fn guesses_max_tokens(source: Format, client: &[u8]) -> bool {
    let set = |path: &str| {
        let value = crate::json::get(client, path);
        value.exists() && value.kind != crate::json::Kind::Null
    };
    match source {
        Format::OpenAI => !set("max_tokens") && !set("max_completion_tokens"),
        Format::Gemini => !crate::json::get(client, "generationConfig.maxOutputTokens").exists(),
        _ => false,
    }
}

/// A recorded Go upstream body without Go's guessed `max_tokens` ([`guesses_max_tokens`]).
pub(crate) fn without_guessed_max_tokens(source: Format, client: &[u8], go_body: &str) -> String {
    let mut body = go_body.as_bytes().to_vec();
    if guesses_max_tokens(source, client) {
        crate::json::delete(&mut body, "max_tokens");
    }
    String::from_utf8(body).expect("a recorded body is UTF-8")
}

/// Go tests whose calls with a payload default rule set `max_tokens: 16384`. Go's guess left
/// the rule nothing to fill; without the guess and with no configured or registered
/// limit, the rule applies, so Rust must send its value.
const PAYLOAD_DEFAULT_MAX_TOKENS: &[&str] =
    &["TestClaudeExecutor_ChatCompletionsDefaultMaxTokensAndPayloadDefaultRule"];

/// Go tests whose upstream body key order comes from Go's random map iteration (several
/// payload-rule params in one Go map): their bodies compare as JSON values.
const GO_MAP_ORDER: &[&str] = &[
    "TestClaudeExecutorPayloadOverrideDisabledThinking",
    "TestClaudePayloadConditionsEvaluateOnceAtFinalBarrier",
];

/// Go v8.0.27 tests that send an API key's caller system text upstream top-level,
/// where cooker moves it after the leading user run as for every request.
/// Rust's body is compared with Go's after
/// `with_relocated_system`, which leaves 6fecc6e's recordings of them unchanged.
const RELOCATES_API_KEY_SYSTEM: &[&str] = &[
    "TestClaudeExecutor_CopiedVSCodeAgentSDKHeadersWithoutMetadataAreCloaked",
    "TestClaudeExecutor_CountTokensUpstream_Cloaked_ExplicitPreservesClientSystemBreakpoint",
    "TestClaudeExecutor_PromptCacheOptionsMode_Explicit_Cloaked_PreservesClientSystemBreakpoint",
    "TestClaudeExecutor_PromptCacheOptionsMode_Explicit_Cloaked_SuppressesAllAutoCacheControl",
];

/// Go tests whose recorded exchange a replay cannot reproduce, with the reason.
const NOT_REPLAYABLE: &[(&str, &str)] = &[
    (
        "TestClaudeExecutor_ExecuteStreamOAuthCancellationIsRequestScoped",
        "cancels the request context while the upstream holds the stream open",
    ),
    (
        "TestClaudeExecutor_ExecuteStreamOAuthStartupCancellationIsRequestScoped",
        "cancels the request context before the upstream answers",
    ),
];

/// A replay's verdict when Rust matches Go.
pub(super) enum Verdict {
    Matched,
    /// Not replayed, for this reason (see [`NOT_REPLAYABLE`]).
    Unverified(&'static str),
}

/// Replays one recorded executor call; `Err` lists how Rust differs from Go.
pub(super) async fn replay(test: &str, record: &Value) -> Result<Verdict, String> {
    if let Some((_, why)) = NOT_REPLAYABLE.iter().find(|(name, _)| *name == test) {
        return Ok(Verdict::Unverified(why));
    }
    let exchanges = record["exchanges"]["exchanges"].as_array().cloned().unwrap_or_default();
    let go_origins = regex::Regex::new(r"http://127\.0\.0\.1:\d+").unwrap();
    let hosts = intercepted_hosts(&exchanges);
    let upstream = Upstream::start(&hosts, replies(&exchanges)).await;
    let config = relocate(
        record["config"].as_str().unwrap_or_default(),
        &go_origins,
        upstream.plain,
    );
    let cfg = Config::parse(&config).map_err(|e| format!("config does not parse: {e:?}"))?;
    let auth = relocate_json(&record["auth"], &go_origins, upstream.plain);
    let mut credential = recorded_credential(&auth);
    let hooks = crate::proxy::Hooks {
        trust: Some(wreq::tls::trust::CertStore::from_pem_stack(upstream.ca.clone()).unwrap()),
        resolve: hosts.iter().map(|h| (h.clone(), upstream.tls)).collect(),
    };
    let executor = ClaudeExecutor::with_hooks(hooks, super::DEFAULT_BASE_URL);
    if crate::oauth::needs_identity(&credential) && executor.needs_prepare(&credential, &cfg) {
        // The runtime prepares before dispatch when readiness is PrepareNow.
        if let Ok(patch) = executor.prepare(&credential, &cfg).await {
            patch.apply(&mut credential.metadata);
        }
    }
    let req = recorded_request(record);
    let kind = record["kind"].as_str().unwrap();
    let chat = req.response_format == Format::OpenAI && kind == "execute_stream";
    // Go's tests swap the executor's clock; the recorded date is what it read.
    let pins = super::tests::pin_today(record["date"].as_str());
    // A direct countTokensUpstream call counts upstream whatever the origin.
    let delegation = super::Delegation {
        count_upstream: kind == "count_tokens_upstream",
        ..Default::default()
    };
    let api_key_identity = sends_as_cooker(&executor, &credential, &cfg, &req, delegation, kind);
    let result = executor.execute_delegated(&credential, req, &cfg, delegation).await;
    drop(pins);
    let go = go_outcome(record, kind, exchanges.is_empty(), &result);
    let rust = rust_outcome(result, go.error.as_ref(), chat).await;
    let mut diffs = Vec::new();
    let seen = upstream.script.lock().unwrap().seen.clone();
    if seen.len() != exchanges.len() {
        diffs.push(format!(
            "upstream requests: rust sent {}, go sent {} ({:?} vs {:?})",
            seen.len(),
            exchanges.len(),
            seen.iter().map(|s| s.target.as_str()).collect::<Vec<_>>(),
            exchanges
                .iter()
                .map(|e| e["url"].as_str().unwrap_or_default())
                .collect::<Vec<_>>()
        ));
    }
    let sent = sent_exchanges(test, record, api_key_identity, &seen, &exchanges, &mut diffs);
    compare_masked(test, record, &exchanges, &sent, (rust, go), &mut diffs);
    if diffs.is_empty() {
        Ok(Verdict::Matched)
    } else {
        Err(diffs.join("\n"))
    }
}
