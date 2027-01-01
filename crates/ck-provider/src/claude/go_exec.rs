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
use crate::exec::{ExecError, ResolvedModel, ResolvedSource};
use crate::format::Format;
use bytes::Bytes;
use ck_config::Config;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::ClaudeExecutor;
use super::tests::client::{Answer as Answered, ClientRequest, answer};

mod upstream;
use upstream::{Answer, End, Reply, Upstream, bytes, header_pairs};
mod compare;
use compare::{Masker, Outcome, go_error, ids, relocate, relocate_json, resolved, rust_error, text};
mod inputs;
pub(super) use inputs::foreign;
use inputs::{intercepted_hosts, recorded_credential, recorded_request, replies, sends_as_cooker};
mod verdict;
use verdict::{compare_masked, go_outcome, rust_outcome, sent_exchanges};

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
    // Go's tests swap the executor's clock; the recorded date is what it read.
    let pins = super::tests::pin_today(record["date"].as_str());
    // A direct countTokensUpstream call counts upstream whatever the origin.
    let delegation = super::Delegation {
        count_upstream: kind == "count_tokens_upstream",
        ..Default::default()
    };
    if kind == "count_tokens" && exchanges.is_empty() && !crate::tokens::first_party(executor.base_url_for(&credential))
    {
        return compatible_count_without_recording(&upstream, &executor, &credential, &cfg, &req).await;
    }
    let api_key_identity = sends_as_cooker(&executor, &credential, &cfg, &req);
    let result = answer(&executor, &credential, &cfg, &req, delegation).await;
    drop(pins);
    let go = go_outcome(record, kind, exchanges.is_empty(), &result);
    let rust = rust_outcome(result, go.error.as_ref());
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
    let sent = sent_exchanges(test, api_key_identity, &seen, &exchanges, &mut diffs);
    compare_masked(test, record, &exchanges, &sent, (rust, go), &mut diffs);
    if diffs.is_empty() {
        Ok(Verdict::Matched)
    } else {
        Err(diffs.join("\n"))
    }
}

// A recorded local count has no upstream response. Check the refusal when the endpoint lacks the route.
async fn compatible_count_without_recording(
    upstream: &Upstream,
    executor: &ClaudeExecutor,
    credential: &Credential,
    cfg: &Config,
    req: &ClientRequest,
) -> Result<Verdict, String> {
    upstream.script.lock().unwrap().replies.push_back(Some(Answer {
        status: 404,
        headers: Vec::new(),
        body: Vec::new(),
        end: End::Complete,
    }));
    let result = answer(executor, credential, cfg, req, super::Delegation::default()).await;
    let script = upstream.script.lock().unwrap();
    if matches!(script.seen.as_slice(), [sent] if sent.target == "/v1/messages/count_tokens?beta=true")
        && result.as_ref().is_err_and(crate::pipeline::refused_local_count)
    {
        Ok(Verdict::Matched)
    } else {
        Err(format!(
            "expected one count request and a refusal; sent {:?}, error {:?}",
            script.seen,
            result.err()
        ))
    }
}
