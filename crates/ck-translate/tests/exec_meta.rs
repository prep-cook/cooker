//! The Meta executor under the execution contract, against a local upstream: the request
//! every client protocol puts on the wire, the canonical response every client egress accepts,
//! the refused count, key minting, and failures before and after the upstream answered.

mod support;

#[path = "exec_meta/apply_patch.rs"]
mod apply_patch;

#[path = "exec_meta/common.rs"]
mod common;
#[path = "exec_meta/failures.rs"]
mod failures;
#[path = "exec_meta/gemini_history.rs"]
mod gemini_history;
#[path = "exec_meta/policy.rs"]
mod policy;
#[path = "exec_meta/recorded.rs"]
mod recorded;

use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, RequestIngress};
use ck_provider::exec::FailureScope;
use ck_provider::meta_exec::{DESTINATION, MetaCapability};
use ck_stream::Terminal;
use ck_translate::responses;
use common::*;
use serde_json::{Value, json};
use support::upstream::{Captured, Reply, StreamUpstream};
use support::{Streams, fence, identity};

/// Every client protocol goes upstream as the Responses request Meta takes, with Meta's
/// headers; its egress accepts the canonical response, streamed and buffered.
#[tokio::test]
async fn every_client_protocol_goes_out_as_meta_and_comes_back() {
    for (protocol, body, streamed, buffered) in [
        ("responses", RESPONSES, "response.completed", r#""status":"completed""#),
        ("chat", CHAT, "[DONE]", r#""finish_reason":"stop""#),
        ("anthropic", ANTHROPIC, "message_stop", r#""stop_reason":"end_turn""#),
        ("gemini", GEMINI, "STOP", "STOP"),
    ] {
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body, 7).await;
        let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        assert_eq!(published.terminal, Some(Terminal::Done), "{protocol}");
        let captured = &upstream.captured()[0];
        assert_eq!(
            (captured.method.as_str(), captured.path.as_str()),
            ("POST", "/responses")
        );
        for (name, value) in [
            ("authorization", "Bearer sk-up"),
            ("user-agent", "cooker"),
            ("x-client-id", "tbh:tui"),
            ("accept", "text/event-stream"),
            ("cache-control", "no-cache"),
            ("content-type", "application/json"),
        ] {
            assert_eq!(captured.header(name), Some(value), "{protocol} {name}");
        }
        let sent = json_body(captured);
        assert_eq!(sent["model"], MODEL, "{protocol}: {sent}");
        assert_eq!(sent["stream"], true, "{protocol}: {sent}");
        assert_eq!(sent["store"], false, "{protocol}: {sent}");
        assert!(sent["instructions"].is_string(), "{protocol}: {sent}");
        for absent in ["stream_options", "client_metadata"] {
            assert!(sent.get(absent).is_none(), "{protocol} {absent}: {sent}");
        }
        for (mode, done) in [(BodyMode::Streaming, streamed), (BodyMode::Buffered, buffered)] {
            let out = egress(&streams, protocol, &mut stream, id, mode).await;
            assert!(
                out.contains("hel") && out.contains("lo") && out.contains(done),
                "{protocol}: {out}"
            );
        }
    }
}

/// The names and values of `captured`'s headers, those of the connection left out.
fn wire_headers(captured: &Captured) -> Vec<(String, &str)> {
    let connection = |n: &str| n.eq_ignore_ascii_case("host") || n.eq_ignore_ascii_case("content-length");
    let mut headers: Vec<_> = (captured.headers.iter())
        .filter(|(n, _)| !connection(n))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.as_str()))
        .collect();
    headers.sort();
    headers
}

const RICH: &str = r#"{"model":"client-model","stream":STREAM,"instructions":"be brief","input":[{"type":"message","role":"system","content":[{"type":"input_text","text":"rules"}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"hi","prompt_cache_breakpoint":{"ttl":"5m"}}]},{"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"},{"type":"function_call_output","call_id":"call_1","output":"found"},{"type":"reasoning","id":"rs_1","summary":[],"content":[{"type":"reasoning_text","text":"thought"}]}],"tools":[{"type":"function","name":"lookup","description":"Look up","parameters":{"type":"object","properties":{"q":{"type":"string"},"n":{"type":"integer"}}}},{"type":"web_search","search_content_types":["text"]},{"type":"custom","name":"grep","description":"Search"},{"type":"function","name":"exec_command","description":"Run","parameters":{"type":"object","properties":{"timeout_ms":{"type":"number"}}}}],"tool_choice":"auto","max_output_tokens":100,"temperature":0.5,"reasoning":{"effort":"high","summary":"auto"},"store":true,"service_tier":"fast","prompt_cache_key":"pk-1","text":{"verbosity":"low"},"user":"u1","safety_identifier":"s1","client_metadata":{"x-codex-window-id":"w1"}}"#;

/// A Responses client's request reaches Meta with Meta's own edits applied and every other
/// member as the client sent it, streamed and buffered.
#[tokio::test]
async fn a_responses_client_reaches_meta_with_its_edits() {
    for stream in [true, false] {
        let body = RICH.replace("STREAM", if stream { "true" } else { "false" });
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let mut exchange = exchange(&upstream);
        exchange.cfg = ck_config::Config::parse(
            "requests:\n  payload:\n    override:\n      - models: [{name: \"muse-*\", protocol: meta}]\n        params: {text.verbosity: high}\n",
        )
        .unwrap();
        exchange
            .credential
            .attributes
            .insert("header:X-Extra".into(), "1".into());
        exchange.headers.insert("x-client", http::HeaderValue::from_static("c"));
        exchange
            .headers
            .insert("user-agent", http::HeaderValue::from_static("codex_cli_rs/0.50.0"));
        let streams = Streams::new();
        let (started, id, _request) = run(
            &streams,
            &exchange,
            "responses",
            Operation::Generate,
            body.as_bytes(),
            9,
        )
        .await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
        let captured = &upstream.captured()[0];
        let mut want: Value = serde_json::from_str(&body).unwrap();
        want["model"] = json!(MODEL);
        want["stream"] = json!(true);
        want["store"] = json!(false);
        want["text"]["verbosity"] = json!("high");
        want["input"][0]["role"] = json!("developer");
        want["input"][1]["content"] = json!([{"type":"input_text","text":"hi"}]);
        want["input"][4].as_object_mut().unwrap().remove("id");
        want["tools"][1] = json!({"type":"web_search"});
        want["tools"][3]["parameters"]["properties"]["timeout_ms"]["type"] = json!("integer");
        want["input"][4]["content"] = json!([]);
        want["input"][4]["summary"] = json!([{"type":"summary_text","text":"thought"}]);
        want.as_object_mut().unwrap().remove("client_metadata");
        assert_eq!(json_body(captured), want, "stream {stream}");
        let want = [
            ("accept", "text/event-stream"),
            ("accept-encoding", "gzip"),
            ("authorization", "Bearer sk-up"),
            ("cache-control", "no-cache"),
            ("content-type", "application/json"),
            ("user-agent", "cooker"),
            ("x-client-id", "tbh:tui"),
            ("x-extra", "1"),
        ];
        assert_eq!(
            wire_headers(captured),
            want.map(|(name, value)| (name.to_owned(), value)),
            "stream {stream}"
        );
    }
}

/// A Responses client's string `input`, however long, goes out as one `input_text` part and its
/// own messages as sent, a one-message untyped array included; every other client's string
/// content goes out as one text part (`output_text` for the assistant).
#[tokio::test]
async fn string_input_and_content_become_text_parts() {
    let text = |role: &str, kind: &str, text: &str| json!({"type":"message","role":role,"content":[{"type":kind,"text":text}]});
    let long = "a".repeat(30_000);
    let own = [
        json!([{"role":"user","content":"hi"}]),
        json!([{"role":"user","content":"hi","input":"x"}]),
        json!([{"type":"message","role":"user","content":"hi"},{"type":"message","role":"assistant","content":"hello"},
            {"type":"message","role":"user","content":"more"}]),
        json!([{"type":"message","role":"user","content":"hi"}]),
    ];
    let turns =
        json!([{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"more"}]);
    let turns_sent = json!([
        text("user", "input_text", "hi"),
        text("assistant", "output_text", "hello"),
        text("user", "input_text", "more")
    ]);
    let mut cases = vec![
        (
            "responses",
            json!({"input":long}),
            json!([text("user", "input_text", &long)]),
        ),
        (
            "responses",
            json!({"instructions":"be brief","input":"hi"}),
            json!([text("user", "input_text", "hi")]),
        ),
        ("chat", json!({"messages":turns}), turns_sent.clone()),
        ("anthropic", json!({"max_tokens":64,"messages":turns}), turns_sent),
    ];
    cases.extend(own.map(|input| ("responses", json!({"input":input}), input)));
    for (protocol, mut body, want) in cases {
        body["model"] = json!("client-model");
        let body = serde_json::to_vec(&body).unwrap();
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let exchange = exchange(&upstream);
        let streams = Streams::new();
        let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, &body, 64).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
        assert_eq!(json_body(&upstream.captured()[0])["input"], want, "{protocol}");
    }
}

/// A credential with only a DCA token mints its key before the request, which goes out with the
/// minted key; a refused mint fails the attempt with nothing sent and the upstream body withheld.
#[tokio::test]
async fn a_credential_without_a_key_mints_one_first() {
    let minted = Reply::json(r#"{"api_key":"minted-key","base_url":""}"#);
    let refused = Reply::status(401, "application/json", r#"{"error":"invalid dca"}"#);
    for (mint, sent) in [(minted, true), (refused, false)] {
        let upstream = StreamUpstream::start([mint, Reply::sse(sse())]).await;
        let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
        exchange.credential.attributes.remove("api_key");
        exchange
            .credential
            .metadata
            .insert("dca_token".into(), json!("dca:only"));
        let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, RESPONSES, 64).await;
        if sent {
            finish(&streams, started.unwrap(), id).await.0.unwrap();
        } else {
            let error = started.err().expect("the attempt fails");
            assert_eq!((error.status, error.scope), (500, FailureScope::Credential));
            assert_eq!(
                &error.body[..],
                b"meta executor: mint API key failed: meta auth: mint key failed (HTTP 401)"
            );
        }
        let captured = upstream.captured();
        assert_eq!(captured.len(), 1 + usize::from(sent));
        assert_eq!(captured[0].path, "/muse-code/key");
        assert_eq!(captured[0].header("authorization"), Some("Bearer dca:only"));
        assert_eq!(json_body(&captured[0]), json!({"dca_token":"dca:only"}));
        if let Some(request) = captured.get(1) {
            assert_eq!(request.header("authorization"), Some("Bearer minted-key"));
            assert_eq!(request.header("user-agent"), Some(ck_provider::meta::USER_AGENT));
        }
    }
}

/// The upstream model's thinking suffix becomes the reasoning effort; the suffix never reaches
/// the wire.
#[tokio::test]
async fn suffix_thinking_reaches_the_upload() {
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let mut exchange = exchange(&upstream);
    exchange.model = format!("{MODEL}(high)");
    let streams = Streams::new();
    let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, RESPONSES, 64).await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    let sent = json_body(&upstream.captured()[0]);
    assert_eq!(sent["model"], MODEL, "{sent}");
    assert_eq!(sent["reasoning"]["effort"], "high", "{sent}");
}

/// A count is refused, as Meta has no token-counting endpoint, and nothing is sent.
#[tokio::test]
async fn a_count_is_refused_before_sending() {
    let body = br#"{"model":"client-model","system":"be brief","messages":[{"role":"user","content":"hi"}]}"#;
    let upstream = StreamUpstream::start([]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, _id, _request) = run(&streams, &exchange, "anthropic", Operation::CountTokens, body, 5).await;
    let error = started.err().expect("the count is refused");
    assert!(ck_provider::pipeline::refused_local_count(&error), "{error:?}");
    assert_eq!(upstream.requests(), 0);
}

/// The outcome of fencing a `protocol` request for Meta, the error by name.
fn fenced(protocol: &str, operation: Operation, body: &[u8]) -> Result<(), String> {
    let streams = Streams::new();
    let mut request = streams.request();
    let (store, id) = (&streams.store, identity(Direction::Request));
    match protocol {
        "chat" => {
            let mut ingress =
                ck_translate::chat::request::Ingress::new(&mut request, store, id, operation, LIMIT).unwrap();
            fence(&mut ingress, &mut request, body, 64, &MetaCapability).map(drop)
        }
        _ => {
            let mut ingress = responses::request::Ingress::new(&mut request, store, id, operation, LIMIT).unwrap();
            fence(&mut ingress, &mut request, body, 64, &MetaCapability).map(drop)
        }
    }
    .map_err(|e| format!("{e:?}"))
}

/// The selector runs Meta credentials through this executor.
#[tokio::test]
async fn the_selector_runs_meta_through_the_executor() {
    let executors = ck_provider::Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let attempt = exchange.attempt();
    assert_eq!(executors.destination(&attempt), Some(DESTINATION));
    let mut request = streams.request();
    let id = identity(Direction::Request);
    let mut ingress =
        ck_translate::chat::request::Ingress::new(&mut request, &streams.store, id, Operation::Generate, LIMIT)
            .unwrap();
    ingress.advance(&mut request, CHAT).unwrap();
    let validated = ingress
        .finish(&mut request, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| executors.refence(&attempt, fenced.view()))
        .unwrap();
    assert_eq!(
        executors.refence(&attempt, validated.view()).unwrap().destination(),
        DESTINATION
    );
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
}
