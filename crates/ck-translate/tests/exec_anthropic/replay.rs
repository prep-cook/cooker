//! Claude-compatible thinking replay on the contract path. An Anthropic client's request on an
//! is-compat Claude API key is prepared as the old route prepared it, with the cached signed
//! turns restored into the client's body; a response is cached only once the canonical ingress
//! published `done`; an upstream rejection of restored thinking clears it.

use super::*;
use ck_provider::exec::{ResolvedModel, ResolvedSource};
use ck_provider::types::Attempt;
use http::HeaderValue;

#[path = "replay/buffered_limits.rs"]
mod buffered_limits;
#[path = "replay/go_recordings.rs"]
mod go_recordings;

/// An API key thinking replay serves: an API-key credential and an is-compat model.
pub(super) struct ReplayKey {
    key: ck_provider::credential::Credential,
    compat: ResolvedModel,
}

impl ReplayKey {
    pub(super) fn new(fixture: &Fixture) -> Self {
        Self::with(fixture, json!({"id": SONNET, "is_compat": true}))
    }

    fn with(fixture: &Fixture, info: Value) -> Self {
        let mut key = fixture.exchange.credential.clone();
        key.attributes.insert("auth_kind".into(), "apikey".into());
        let info = ck_provider::registry::ModelInfo::from_raw(info.as_object().unwrap().clone()).unwrap();
        let compat = ResolvedModel {
            info,
            source: ResolvedSource::ApiKey,
        };
        Self { key, compat }
    }

    pub(super) fn attempt<'a>(&'a self, fixture: &'a Fixture) -> Attempt<'a> {
        Attempt {
            credential: &self.key,
            resolved_model: Some(&self.compat),
            ..fixture.exchange.attempt()
        }
    }
}

/// A fixture whose client names its own Claude Code session, so tests sharing the process-wide
/// replay cache never read each other's turns.
fn session_fixture(upstream: &StreamUpstream, model: &str, session: &str) -> Fixture {
    let mut fixture = Fixture::new(upstream, model);
    let session = HeaderValue::from_str(session).unwrap();
    fixture.exchange.headers.insert("x-claude-code-session-id", session);
    fixture
}

/// Runs an Anthropic client's `body` on `attempt` to the end of its response.
async fn turn(fixture: &Fixture, attempt: &Attempt<'_>, body: &[u8]) -> Result<(), ExecError> {
    turn_while(fixture, attempt, body, true).await
}

/// `turn`, whose client is still there or left once the request was sent.
async fn turn_while(fixture: &Fixture, attempt: &Attempt<'_>, body: &[u8], live: bool) -> Result<(), ExecError> {
    let mut request = fixture.streams.request();
    let (store, id) = (&fixture.streams.store, identity(Direction::Request));
    let mut ingress = anthropic::request::Ingress::new(&mut request, store, id, Operation::Generate, LIMIT).unwrap();
    for chunk in body.chunks(7) {
        ingress.advance(&mut request, chunk).unwrap();
    }
    let validated = ingress
        .finish(&mut request, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| fixture.executors.refence(attempt, fenced.view()))
        .unwrap();
    let resend = || live;
    let mut handle = fixture
        .exchange
        .request_with(validated, body)
        .with_resend_fence(&resend);
    let response = fixture.streams.response(&request);
    let readers = fixture.streams.readers(response.id());
    let started = fixture
        .executors
        .start(attempt, &mut handle, &mut request, response, readers)
        .await?;
    started.producer.await.unwrap()
}

/// The assistant turn replay caches: signed thinking, then a tool call.
fn signed(signature: &str, tool: &str) -> Value {
    json!([
        {"type": "thinking", "thinking": "plan", "signature": signature},
        {"type": "text", "text": "Calling."},
        {"type": "tool_use", "id": tool, "name": "read", "input": {"path": "a"}},
    ])
}

/// The same turn as a client sends it back, without its thinking.
fn unsigned(tool: &str) -> Value {
    json!([
        {"type": "text", "text": "Calling."},
        {"type": "tool_use", "id": tool, "name": "read", "input": {"path": "a"}},
    ])
}

/// A buffered Messages answer carrying `content`.
fn message(content: &Value) -> String {
    json!({
        "id": "msg_r", "type": "message", "role": "assistant", "model": SONNET, "content": content,
        "stop_reason": "tool_use", "stop_sequence": null, "usage": {"input_tokens": 3, "output_tokens": 2},
    })
    .to_string()
}

fn event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// The streamed answer of [`signed`]; `tail` follows the thinking block.
fn streamed_with(signature: &str, tail: &[String]) -> String {
    let mut out = event(
        "message_start",
        json!({"type": "message_start", "message": {"id": "msg_s", "type": "message", "role": "assistant",
            "model": SONNET, "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 3, "output_tokens": 1}}}),
    );
    let block = |index: u64, block: Value| {
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": block}),
        )
    };
    let delta = |index: u64, delta: Value| {
        event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        )
    };
    let stop = |index: u64| {
        event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        )
    };
    out += &block(0, json!({"type": "thinking", "thinking": "", "signature": ""}));
    out += &delta(0, json!({"type": "thinking_delta", "thinking": "plan"}));
    out += &delta(0, json!({"type": "signature_delta", "signature": signature}));
    out += &stop(0);
    for part in tail {
        out += part;
    }
    out
}

fn streamed(signature: &str, tool: &str) -> String {
    let block = |index: u64, block: Value| {
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": block}),
        )
    };
    let delta = |index: u64, delta: Value| {
        event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        )
    };
    let stop = |index: u64| {
        event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        )
    };
    let tail = [
        block(1, json!({"type": "text", "text": ""})),
        delta(1, json!({"type": "text_delta", "text": "Calling."})),
        stop(1),
        block(2, json!({"type": "tool_use", "id": tool, "name": "read", "input": {}})),
        delta(
            2,
            json!({"type": "input_json_delta", "partial_json": "{\"path\":\"a\"}"}),
        ),
        stop(2),
        event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 2}}),
        ),
        event("message_stop", json!({"type": "message_stop"})),
    ];
    streamed_with(signature, &tail)
}

/// The first turn of a conversation.
fn opening(stream: bool) -> Vec<u8> {
    serde_json::to_vec(&json!({"model": "m", "max_tokens": 64, "stream": stream,
        "messages": [{"role": "user", "content": "hi"}]}))
    .unwrap()
}

/// The next turn, which sends `assistant` back with the tool's result.
fn next(assistant: &Value, stream: bool) -> Vec<u8> {
    serde_json::to_vec(&json!({"model": "m", "max_tokens": 64, "stream": stream, "messages": [
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": assistant},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool_of(assistant), "content": "x"}]},
    ]}))
    .unwrap()
}

fn tool_of(assistant: &Value) -> Value {
    assistant
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool_use")
        .unwrap()["id"]
        .clone()
}

/// The assistant content of upstream request `index`.
fn assistant_sent(upstream: &StreamUpstream, index: usize) -> Value {
    let captured = &upstream.captured()[index];
    let body: Value = serde_json::from_slice(&captured.body).unwrap();
    body["messages"][1]["content"].clone()
}

#[tokio::test]
async fn replay_eligible_requests_take_the_contract_path() {
    let upstream = StreamUpstream::start([Reply::json(MESSAGE)]).await;
    let fixture = Fixture::new(&upstream, SONNET);
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    assert_eq!(fixture.executors.destination(&attempt), Some("anthropic"));
    let plain = br#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#;
    turn(&fixture, &attempt, plain).await.unwrap();
    assert_eq!(upstream.requests(), 1);
}

#[tokio::test]
async fn a_streamed_turn_is_cached_once_complete_and_restored_next_turn() {
    let replies = [Reply::sse(streamed("sig-s1", "toolu_s1")), Reply::sse(SSE)];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0001-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(true)).await.unwrap();
    turn(&fixture, &attempt, &next(&unsigned("toolu_s1"), true))
        .await
        .unwrap();
    assert_eq!(assistant_sent(&upstream, 1), signed("sig-s1", "toolu_s1"));
}

#[tokio::test]
async fn a_buffered_turn_is_cached_once_complete_and_restored_next_turn() {
    let first = message(&signed("sig-b1", "toolu_b1"));
    let upstream = StreamUpstream::start([Reply::json(first), Reply::json(MESSAGE)]).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0002-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(false)).await.unwrap();
    turn(&fixture, &attempt, &next(&unsigned("toolu_b1"), false))
        .await
        .unwrap();
    assert_eq!(assistant_sent(&upstream, 1), signed("sig-b1", "toolu_b1"));
}

/// A buffered answer the canonical ingress refuses (no stop reason) fails the attempt, and its
/// replayable content is not cached: the old arm cached a buffered body's `content` before any
/// verdict.
#[tokio::test]
async fn a_turn_the_canonical_ingress_refuses_is_not_cached() {
    let mut refused: Value = serde_json::from_str(&message(&signed("sig-r1", "toolu_r1"))).unwrap();
    refused["stop_reason"] = Value::Null;
    let replies = [Reply::json(refused.to_string()), Reply::json(MESSAGE)];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0003-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    assert!(turn(&fixture, &attempt, &opening(false)).await.is_err());
    turn(&fixture, &attempt, &next(&unsigned("toolu_r1"), false))
        .await
        .unwrap();
    assert_eq!(assistant_sent(&upstream, 1), unsigned("toolu_r1"));
}

/// A body cut before `message_stop` is not cached.
#[tokio::test]
async fn a_cut_turn_is_not_cached() {
    let body = streamed("sig-c1", "toolu_c1");
    let cut = body.find("event: message_stop").unwrap();
    let replies = [Reply::sse(body).cut_after(cut), Reply::sse(SSE)];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0004-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    assert!(turn(&fixture, &attempt, &opening(true)).await.is_err());
    turn(&fixture, &attempt, &next(&unsigned("toolu_c1"), true))
        .await
        .unwrap();
    assert_eq!(assistant_sent(&upstream, 1), unsigned("toolu_c1"));
}

/// The upstream refuses a request carrying restored thinking: the cached turns are dropped.
#[tokio::test]
async fn an_upstream_refusal_of_restored_thinking_clears_it() {
    let refusal = r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad request"}}"#;
    let replies = [
        Reply::json(message(&signed("sig-u1", "toolu_u1"))),
        Reply::status(400, "application/json", refusal),
        Reply::json(MESSAGE),
    ];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0005-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(false)).await.unwrap();
    let back = next(&unsigned("toolu_u1"), false);
    let refused = turn(&fixture, &attempt, &back).await.unwrap_err();
    assert_eq!(refused.status, 400);
    assert_eq!(assistant_sent(&upstream, 1), signed("sig-u1", "toolu_u1"));
    turn(&fixture, &attempt, &back).await.unwrap();
    assert_eq!(assistant_sent(&upstream, 2), unsigned("toolu_u1"));
}

/// An `error` event in a stream that carried restored thinking drops the cached turns.
#[tokio::test]
async fn an_error_event_after_restored_thinking_clears_it() {
    let start = &SSE[..SSE.find("event: content_block_start").unwrap()];
    let failed = format!(
        "{start}{}",
        event(
            "error",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})
        )
    );
    let replies = [
        Reply::sse(streamed("sig-e1", "toolu_e1")),
        Reply::sse(failed),
        Reply::sse(SSE),
    ];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0006-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(true)).await.unwrap();
    let back = next(&unsigned("toolu_e1"), true);
    assert!(turn(&fixture, &attempt, &back).await.is_err());
    assert_eq!(assistant_sent(&upstream, 1), signed("sig-e1", "toolu_e1"));
    turn(&fixture, &attempt, &back).await.unwrap();
    assert_eq!(assistant_sent(&upstream, 2), unsigned("toolu_e1"));
}

const OPUS: &str = "claude-opus-5-5";

/// `turns` restored as completed ones: the conversation went on after each tool result.
fn history(turns: &[Value]) -> Vec<u8> {
    let mut messages = vec![json!({"role": "user", "content": "hi"})];
    for assistant in turns {
        messages.push(json!({"role": "assistant", "content": assistant}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tool_of(assistant), "content": "x"}]}));
    }
    messages.push(json!({"role": "assistant", "content": "done"}));
    messages.push(json!({"role": "user", "content": "again"}));
    serde_json::to_vec(
        &json!({"model": "m", "max_tokens": 4096, "thinking": {"type": "adaptive"}, "messages": messages}),
    )
    .unwrap()
}

/// The upstream rejects the restored history and the old route's recovery resends it without
/// completed thinking: the cached turns are dropped and the recovered answer is not cached.
#[tokio::test]
async fn a_recovered_history_rejection_drops_the_cache_and_caches_nothing() {
    let rejection =
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"Invalid signature in thinking block"}}"#;
    let replies = [
        Reply::json(message(&signed("sig-h1", "toolu_h1"))),
        Reply::status(400, "application/json", rejection),
        Reply::json(message(&signed("sig-h2", "toolu_h2"))),
        Reply::json(MESSAGE),
    ];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, OPUS, "5a1f3c2e-0007-4222-8333-444455556666");
    let info = json!({"id": OPUS, "is_compat": true, "thinking": {"levels": ["low", "high"]}});
    let key = ReplayKey::with(&fixture, info);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(false)).await.unwrap();
    turn(&fixture, &attempt, &history(&[unsigned("toolu_h1")]))
        .await
        .unwrap();
    let sent: Vec<Value> = upstream.captured()[1..3]
        .iter()
        .map(|c| serde_json::from_slice::<Value>(&c.body).unwrap()["messages"][1]["content"].clone())
        .collect();
    assert_eq!(
        sent[0],
        signed("sig-h1", "toolu_h1"),
        "the first send carries the restored turn"
    );
    assert_eq!(sent[1], unsigned("toolu_h1"), "the recovery drops its thinking");
    turn(
        &fixture,
        &attempt,
        &history(&[unsigned("toolu_h1"), unsigned("toolu_h2")]),
    )
    .await
    .unwrap();
    let last: Value = serde_json::from_slice(&upstream.captured()[3].body).unwrap();
    let restored = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .any(|part| part["type"] == "thinking");
    assert!(!restored, "nothing restored: {last}");
}

/// A rejected history is not sent again once the attempt's fence closed.
#[tokio::test]
async fn a_history_rejection_is_not_recovered_for_a_departed_client() {
    let rejection =
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"Invalid signature in thinking block"}}"#;
    let replies = [
        Reply::json(message(&signed("sig-j1", "toolu_j1"))),
        Reply::status(400, "application/json", rejection),
        Reply::json(MESSAGE),
    ];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, OPUS, "5a1f3c2e-0009-4222-8333-444455556666");
    let info = json!({"id": OPUS, "is_compat": true, "thinking": {"levels": ["low", "high"]}});
    let key = ReplayKey::with(&fixture, info);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(false)).await.unwrap();
    let error = turn_while(&fixture, &attempt, &history(&[unsigned("toolu_j1")]), false)
        .await
        .unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(upstream.captured().len(), 2);
}

/// A request carrying a compaction block runs on the contract path without replay: nothing is
/// restored into it and its answer is not cached.
#[tokio::test]
async fn a_compaction_request_neither_restores_nor_caches() {
    let replies = [
        Reply::json(message(&signed("sig-k1", "toolu_k1"))),
        Reply::json(message(&signed("sig-k2", "toolu_k2"))),
        Reply::json(MESSAGE),
    ];
    let upstream = StreamUpstream::start(replies).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0008-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(false)).await.unwrap();
    let compaction = json!({"type": "compaction", "content": "Summary.", "signature": "c2lnbmVk"});
    let compacted = serde_json::to_vec(&json!({"model": "m", "max_tokens": 64, "messages": [
        {"role": "assistant", "content": [compaction]},
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": unsigned("toolu_k1")},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_k1", "content": "x"}]},
    ]}))
    .unwrap();
    turn(&fixture, &attempt, &compacted).await.unwrap();
    let sent: Value = serde_json::from_slice(&upstream.captured()[1].body).unwrap();
    assert_eq!(sent["messages"][2]["content"], unsigned("toolu_k1"), "{sent}");
    turn(&fixture, &attempt, &next(&unsigned("toolu_k2"), false))
        .await
        .unwrap();
    assert_eq!(assistant_sent(&upstream, 2), unsigned("toolu_k2"));
}

/// Runs `body` like [`turn`] and keeps the response stream: its id, and the allocation handle
/// the client egress and the settlement read with (`Started::stream`).
async fn turn_kept(
    fixture: &Fixture,
    attempt: &Attempt<'_>,
    body: &[u8],
) -> (Result<(), ExecError>, u64, Option<Writer>) {
    let mut request = fixture.streams.request();
    let (store, id) = (&fixture.streams.store, identity(Direction::Request));
    let mut ingress = anthropic::request::Ingress::new(&mut request, store, id, Operation::Generate, LIMIT).unwrap();
    ingress.advance(&mut request, body).unwrap();
    let validated = ingress
        .finish(&mut request, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| fixture.executors.refence(attempt, fenced.view()))
        .unwrap();
    let mut handle = fixture.exchange.request_with(validated, body);
    let response = fixture.streams.response(&request);
    let id = response.id();
    let readers = fixture.streams.readers(id);
    match fixture
        .executors
        .start(attempt, &mut handle, &mut request, response, readers)
        .await
    {
        Ok(started) => (started.producer.await.unwrap(), id, Some(started.stream)),
        Err(error) => (Err(error), id, None),
    }
}

/// The attempt's canonical usage as the service reads it for settlement: ck-server's flow
/// runs `usage_snapshot::read` on the response stream and hands its attempt usage to
/// `DataControl::complete`.
async fn settled_usage(
    fixture: &Fixture,
    stream: &Writer,
    id: u64,
) -> Option<ck_provider::usage_snapshot::CanonicalUsage> {
    let (usage, _) = ck_provider::usage_snapshot::read(stream.allocator(), fixture.streams.reader(id)).await;
    usage.attempt().cloned()
}

/// A later explicit 0 never erases a count the upstream reported earlier: the
/// settlement reads every reported token, and the quota deducts them
/// once.
#[tokio::test]
async fn a_later_zero_keeps_the_reported_counts_and_is_charged_once() {
    let body = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"msg_z","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"usage":{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2,"cache_creation":{"ephemeral_5m_input_tokens":2}}}}"#,
        "\n\nevent: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        "\n\nevent: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
        "\n\nevent: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "\n\nevent: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":0,"output_tokens":7,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}"#,
        "\n\nevent: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );
    let upstream = StreamUpstream::start([Reply::sse(body)]).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0010-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let (outcome, id, stream) = turn_kept(&fixture, &key.attempt(&fixture), &opening(true)).await;
    outcome.unwrap();
    let usage = settled_usage(&fixture, &stream.unwrap(), id).await.unwrap();
    assert_eq!(usage.input_uncached_tokens, Some(5));
    assert_eq!(usage.cache_read_tokens, Some(3));
    assert_eq!(usage.cache_write_tokens, Some(2));
    assert_eq!(usage.cache_write_5m_tokens, Some(2));
    assert_eq!(usage.input_tokens, Some(10));
    assert_eq!(usage.output_tokens, Some(7));
    assert_eq!(usage.total_tokens, Some(17));

    // ck-server's flow settles the attempt with these three numbers.
    let store = Arc::new(Saved::default());
    ck_quota::initialize(&*store, "demo", 100).unwrap();
    let (quota, writer) = ck_quota::start(store.clone(), Arc::new(ck_quota::TokioClock))
        .await
        .unwrap();
    let admission = quota.admit("demo").unwrap();
    let mut scope = admission.scope();
    scope.observe(ck_quota::Usage {
        total: usage.total_tokens,
        input: usage.input_tokens,
        output: usage.output_tokens,
    });
    let settled = quota.settle(&mut scope).unwrap();
    assert_eq!(settled.charge, ck_quota::Charge::Reported(17));
    assert_eq!(settled.remaining, 83);
    assert_eq!(quota.settle(&mut scope), Err(ck_quota::SettleError::AlreadySettled));
    assert_eq!(quota.balance("demo"), Some(83));
    writer.shutdown().await.unwrap();
}

/// An in-memory quota image.
#[derive(Default)]
struct Saved(Mutex<Option<ck_quota::Snapshot>>);

impl ck_quota::Store for Saved {
    fn load(&self) -> std::io::Result<Option<ck_quota::Snapshot>> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn save(&self, snapshot: &ck_quota::Snapshot) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(snapshot.clone());
        Ok(())
    }
}
