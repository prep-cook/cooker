//! The local token count, the native compact and the selector arm.

use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, RequestIngress};
use ck_provider::exec::FailureScope;
use ck_stream::Terminal;
use ck_translate::responses;

use crate::common::*;
use crate::support::upstream::{Reply, StreamUpstream};
use crate::support::{Streams, identity};

/// Codex has no token-counting endpoint: a count is refused and nothing is sent, for every
/// protocol with a count route (Chat and Responses have none; the local tokenizer is gone).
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

/// A compact refusal never cools the model: a missing endpoint stops the request, another
/// failure moves on, and authentication and quota are the credential's.
#[tokio::test]
async fn a_compact_refusal_leaves_the_model_alone() {
    let limit = r#"{"error":{"type":"usage_limit_reached"}}"#;
    for (status, answer, scope) in [
        (404, r#"{"error":{"message":"no"}}"#, FailureScope::Request),
        (405, "{}", FailureScope::Request),
        (501, "{}", FailureScope::Request),
        (500, "boom", FailureScope::Transport),
        (503, "busy", FailureScope::Transport),
        (401, "{}", FailureScope::Credential),
        (429, limit, FailureScope::Credential),
    ] {
        let upstream = StreamUpstream::start([Reply::status(status, "application/json", answer)]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let body = br#"{"model":"client-model","input":[{"role":"user","content":"hi"}]}"#;
        let (started, _, _request) = run(&streams, &exchange, "responses", Operation::Compact, body, 64).await;
        let error = started.err().expect("the attempt fails");
        assert_eq!((error.status, error.scope), (status, scope));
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
