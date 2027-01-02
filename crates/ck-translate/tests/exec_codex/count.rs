//! Count refusals, native compact and the selector arm.

use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, RequestIngress};
use ck_provider::exec::FailureScope;
use ck_stream::Terminal;
use ck_translate::responses;

use crate::common::*;
use crate::support::upstream::{Reply, StreamUpstream};
use crate::support::{Streams, identity};

/// A key on a relay cannot count, so nothing goes upstream.
#[tokio::test]
async fn a_count_is_refused() {
    let anthropic = br#"{"model":"client-model","system":"be brief","messages":[{"role":"user","content":"hi"}]}"#;
    for (protocol, body) in [("anthropic", &anthropic[..]), ("gemini", GEMINI)] {
        let upstream = StreamUpstream::start([]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, _, _request) = run(&streams, &exchange, protocol, Operation::CountTokens, body, 5).await;
        let error = started
            .err()
            .unwrap_or_else(|| panic!("{protocol}: the count is refused"));
        assert!(
            ck_provider::pipeline::refused_local_count(&error),
            "{protocol}: {error:?}"
        );
        assert_eq!(upstream.requests(), 0, "{protocol}");
    }
}

/// Compact is the backend's native `/responses/compact`: buffered, no `stream` member, the
/// upstream model, and the compaction items in the canonical stream.
#[tokio::test]
async fn compact_goes_to_the_native_compact() {
    let compaction = r#"{"id":"cmp_1","object":"response.compaction","created_at":4,"model":"gpt-5","output":[{"id":"i","type":"compaction","encrypted_content":"secret"}],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}"#;
    let upstream = StreamUpstream::start([Reply::json(compaction)]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let body = br#"{"model":"client-model","input":[{"role":"user","content":"hi"}]}"#;
    let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Compact, body, 64).await;
    let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    let captured = &upstream.captured()[0];
    assert_eq!(captured.path, "/responses/compact");
    assert_eq!(captured.header("accept"), Some("application/json"));
    let sent = json_body(captured);
    assert_eq!(sent["model"], MODEL, "{sent}");
    assert!(sent.get("stream").is_none(), "{sent}");
    let out = egress_for(
        &streams,
        "responses",
        &mut stream,
        id,
        BodyMode::Buffered,
        Operation::Compact,
    )
    .await;
    assert!(out.contains("secret"), "{out}");
}

/// A relay has no compact endpoint and OpenAI's own fails for some models; the same key then
/// compacts with a trigger.
#[tokio::test]
async fn compact_falls_back_to_a_trigger() {
    let compact = concat!(
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"compaction\",\"id\":\"cmp_1\",\"encrypted_content\":\"secret\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n",
    );
    for (status, error) in [
        (404, r#"{"detail":"Not Found","usage":{"input_tokens":99}}"#),
        (405, "{}"),
        (500, r#"{"error":{"message":"failed to finish compaction parser"}}"#),
        (501, "{}"),
    ] {
        let upstream =
            StreamUpstream::start([Reply::status(status, "application/json", error), Reply::sse(compact)]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let body = br#"{"model":"client-model","input":[{"role":"user","content":"hi"}]}"#;
        let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Compact, body, 64).await;
        let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        assert_eq!(published.terminal, Some(Terminal::Done));
        let captured = upstream.captured();
        let [first, second] = captured.as_slice() else {
            panic!("expected two requests after {status}");
        };
        assert_eq!(first.path, "/responses/compact");
        assert_eq!(second.path, "/responses");
        assert_eq!(first.header("authorization"), second.header("authorization"));
        let mut expected = json_body(first);
        expected["stream"] = serde_json::json!(true);
        expected["store"] = serde_json::json!(false);
        expected["input"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type":"compaction_trigger"}));
        assert_eq!(json_body(second), expected);
        let out = egress_for(
            &streams,
            "responses",
            &mut stream,
            id,
            BodyMode::Buffered,
            Operation::Compact,
        )
        .await;
        let out: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["output"][0]["encrypted_content"], "secret");
        assert_eq!(out["usage"]["input_tokens"], 3);
    }
}

/// A compact refusal never cools the model, also when both ways fail.
#[tokio::test]
async fn compact_returns_the_trigger_refusal_without_model_cooldown() {
    use ck_provider::classify::skips_cooldown;

    let upstream = StreamUpstream::start([
        Reply::status(404, "application/json", r#"{"detail":"Not Found"}"#),
        Reply::status(500, "application/json", r#"{"error":{"message":"trigger refused"}}"#),
    ])
    .await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let body = br#"{"model":"client-model","input":"hi"}"#;
    let (started, _, _request) = run(&streams, &exchange, "responses", Operation::Compact, body, 64).await;
    let error = started.err().expect("the attempt fails");
    assert_eq!((error.status, error.scope), (500, FailureScope::Transport));
    assert!(String::from_utf8_lossy(&error.body).contains("trigger refused"));
    assert!(skips_cooldown(&error));
    assert_eq!(upstream.requests(), 2);
}

/// A refused request stops, another failure moves on, and authentication and quota are the
/// credential's; none of them asks a second time.
#[tokio::test]
async fn other_compact_failures_do_not_retry() {
    let limit = r#"{"error":{"type":"usage_limit_reached"}}"#;
    for (reply, status, scope) in [
        (Reply::status(400, "application/json", "{}"), 400, FailureScope::Request),
        (
            Reply::status(401, "application/json", "{}"),
            401,
            FailureScope::Credential,
        ),
        (
            Reply::status(429, "application/json", limit),
            429,
            FailureScope::Credential,
        ),
        (
            Reply::status(503, "application/json", "busy"),
            503,
            FailureScope::Transport,
        ),
        (Reply::reset(), 502, FailureScope::Transport),
    ] {
        let upstream = StreamUpstream::start([reply]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let body = br#"{"model":"client-model","input":[{"role":"user","content":"hi"}]}"#;
        let (started, _, _request) = run(&streams, &exchange, "responses", Operation::Compact, body, 64).await;
        let error = started.err().expect("the attempt fails");
        assert_eq!((error.status, error.scope), (status, scope));
        assert_eq!(upstream.requests(), 1);
    }
}

/// A streamed compact is refused at the fence: the backend's compact is buffered only.
#[tokio::test]
async fn a_streamed_compact_is_refused() {
    let streams = Streams::new();
    let upstream = StreamUpstream::start([]).await;
    let exchange = exchange(&upstream);
    let mut request = streams.request();
    let id = identity(Direction::Request);
    let mut ingress =
        responses::request::Ingress::new(&mut request, &streams.store, id, Operation::Compact, LIMIT).unwrap();
    let attempt = exchange.attempt();
    let body = br#"{"model":"client-model","stream":true,"input":"hi"}"#;
    let executors = selector();
    ingress.advance(&mut request, body).unwrap();
    assert!(
        ingress
            .finish(&mut request, &ck_provider::codec::ClientCapability)
            .and_then(|fenced| executors.refence(&attempt, fenced.view()))
            .is_err()
    );
}

fn selector() -> ck_provider::Executors {
    ck_provider::Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: executor(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    }
}

/// The selector sends Codex credentials through this executor.
#[tokio::test]
async fn the_selector_runs_codex_through_the_executor() {
    let executors = selector();
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let attempt = exchange.attempt();
    assert_eq!(
        executors.destination(&attempt),
        Some(ck_provider::codex_exec::DESTINATION)
    );
    let mut request = streams.request();
    let id = identity(Direction::Request);
    let mut ingress =
        ck_translate::chat::request::Ingress::new(&mut request, &streams.store, id, Operation::Generate, LIMIT)
            .unwrap();
    for chunk in CHAT.chunks(16) {
        ingress.advance(&mut request, chunk).unwrap();
    }
    let validated = ingress
        .finish(&mut request, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| executors.refence(&attempt, fenced.view()))
        .unwrap();
    let refenced = executors.refence(&attempt, validated.view()).unwrap();
    assert_eq!(refenced.destination(), ck_provider::codex_exec::DESTINATION);
    let response = streams.response(&request);
    let id = response.id();
    let mut handle = exchange.request(validated);
    let started = executors
        .start(&attempt, &mut handle, &mut request, response, streams.readers(id))
        .await
        .unwrap();
    let (outcome, published, _stream) = finish(&streams, started, id).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert_eq!(upstream.requests(), 1);
}
