//! The body rules of a Responses client's request, and the reasoning replay of Claude clients
//! keyed by the execution session.

use ck_provider::codec::Operation;
use http::HeaderValue;

use crate::common::*;
use crate::support::Streams;
use crate::support::upstream::{Reply, StreamUpstream};

const RICH: &str = r#"{"model":"client-model","stream":STREAM,"instructions":"be brief","input":[{"type":"message","role":"system","content":[{"type":"input_text","text":"rules"}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"hi","prompt_cache_breakpoint":{"ttl":"5m"}}]},{"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"},{"type":"function_call_output","call_id":"call_1","output":"found"}],"tools":[{"type":"function","name":"lookup","description":"Look up","parameters":{"type":"object","properties":{"q":{"type":"string"}}}},{"type":"web_search_preview"}],"tool_choice":"auto","max_output_tokens":100,"temperature":0.5,"reasoning":{"effort":"high","summary":"auto"},"store":true,"service_tier":"fast","prompt_cache_key":"pk-1","text":{"verbosity":"low"},"user":"u1","truncation":"auto","include":["web_search_call.action.sources"],"client_metadata":{"x-codex-window-id":"w1"}}"#;

/// The Codex rules on a Responses client's body, streamed and buffered.
#[tokio::test]
async fn a_responses_body_takes_the_codex_rules() {
    for stream in [true, false] {
        let body = RICH.replace("STREAM", if stream { "true" } else { "false" });
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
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
        let want = serde_json::json!({
            "model": MODEL,
            "stream": true,
            "store": false,
            "instructions": "be brief",
            "input": [
                {"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_1","output":"found"},
            ],
            "tools": [
                {"type":"function","name":"lookup","description":"Look up","parameters":{"type":"object","properties":{"q":{"type":"string"}}}},
                {"type":"web_search"},
            ],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "max_output_tokens": 100,
            "reasoning": {"effort":"high","summary":"auto"},
            "service_tier": "priority",
            "prompt_cache_key": "pk-1",
            "text": {"verbosity":"low"},
            "include": ["reasoning.encrypted_content","web_search_call.action.sources"],
            "client_metadata": {"x-codex-window-id":"w1"},
        });
        assert_eq!(json_body(&upstream.captured()[0]), want, "stream {stream}");
    }
}

#[tokio::test]
async fn api_key_forwards_an_image_call_in_full_history_without_adding_a_tool() {
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let image = serde_json::json!({"type":"image_generation_call","id":"ig_1","status":"completed","result":"AAEC"});
    let body = serde_json::json!({"model":"client-model","input":[
        {"role":"user","content":"draw a cat"}, image, {"role":"user","content":"describe it"}
    ]});
    let body = serde_json::to_vec(&body).unwrap();
    let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, &body, 9).await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    let sent = json_body(&upstream.captured()[0]);
    assert_eq!(sent["input"][1], image);
    assert!(sent.get("tools").is_none(), "{sent}");
}

/// A payload filter removes what the executor itself adds: the image tool and the empty
/// instructions, for the model it names only.
#[tokio::test]
async fn payload_filters_remove_what_the_executor_adds() {
    let filter = "requests:\n  payload:\n    filter:\n      - models: [{name: gpt-5.6-sol}]\n        params: ['tools.#(type==\"image_generation\")#', instructions, prompt_cache_key]\n";
    for (model, filtered) in [("gpt-5.6-sol", true), ("gpt-5.6-luna", false)] {
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
        exchange.credential.attributes.remove("api_key");
        exchange
            .credential
            .metadata
            .insert("access_token".into(), "fixture".into());
        exchange.model = model.into();
        exchange.cfg = ck_config::Config::parse(filter).unwrap();
        let body = br#"{"model":"client-model","stream":true,"input":"hi","prompt_cache_key":"pk"}"#;
        let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, body, 9).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
        let sent = json_body(&upstream.captured()[0]);
        let image = sent["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "image_generation"));
        assert_eq!(image, !filtered, "{model}: {sent}");
        for name in ["instructions", "prompt_cache_key"] {
            assert_eq!(sent.get(name).is_none(), filtered, "{model}: {sent}");
        }
    }
}

/// A well-formed encrypted reasoning token (version, timestamp, IV, one AES block, HMAC).
const SIGNATURE: &str =
    "gAAAAAAAAAAABwcHBwcHBwcHBwcHBwcHBwkJCQkJCQkJCQkJCQkJCQkDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAw==";

/// A completed turn with reasoning, as the backend reports it.
fn reasoning_turn() -> String {
    event(
        "response.completed",
        &r#"{"type":"response.completed","response":{"id":"resp_1","object":"response","created_at":1,"status":"completed","model":"gpt-5","output":[{"id":"rs_1","type":"reasoning","encrypted_content":"SIG","summary":[]},{"id":"msg_1","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}]}}"#
            .replace("SIG", SIGNATURE),
    )
}

/// A Claude client drops Codex's encrypted reasoning from its history. The executor caches a
/// completed turn per execution session and puts its reasoning back into the next request of
/// that session only.
#[tokio::test]
async fn claude_reasoning_is_replayed_within_its_execution_session() {
    let first =
        br#"{"model":"client-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let next = br#"{"model":"client-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"more"}]}"#;
    let upstream = StreamUpstream::start([Reply::sse(reasoning_turn()), Reply::sse(sse()), Reply::sse(sse())]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let executor = executor();
    for (session, body) in [("ws-1", &first[..]), ("ws-1", &next[..]), ("ws-2", &next[..])] {
        let on = (&executor, Some(session));
        let (started, id, _request) = run_on(on, &streams, &exchange, "anthropic", Operation::Generate, body, 64).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
    }
    let captured = upstream.captured();
    let replayed = json_body(&captured[1]);
    let items = replayed["input"].as_array().unwrap();
    let reasoning = items
        .iter()
        .position(|i| i["type"] == "reasoning")
        .expect("the turn's reasoning is replayed");
    assert_eq!(items[reasoning]["encrypted_content"], SIGNATURE, "{replayed}");
    let assistant = items.iter().position(|i| i["role"] == "assistant").unwrap();
    assert!(reasoning < assistant, "{replayed}");
    let other = json_body(&captured[2]);
    assert!(
        other["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["type"] != "reasoning"),
        "{other}"
    );
}

/// Thinking off reaches the upstream explicitly unless the client also supplies an effort.
#[tokio::test]
async fn explicit_thinking_off_reaches_codex() {
    let anthropic = br#"{"model":"client-model","max_tokens":64,"stream":true,"thinking":{"type":"disabled"},"messages":[{"role":"user","content":"hi"}]}"#;
    let between_tools = br#"{"model":"client-model","max_tokens":64,"stream":true,"thinking":{"type":"between_tools"},"messages":[{"role":"user","content":"hi"}]}"#;
    let explicit_effort = br#"{"model":"client-model","max_tokens":64,"stream":true,"thinking":{"type":"between_tools"},"output_config":{"effort":"low"},"messages":[{"role":"user","content":"hi"}]}"#;
    let gemini = br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"thinkingConfig":{"thinkingBudget":0}}}"#;
    for (protocol, body, effort) in [
        ("anthropic", &anthropic[..], "none"),
        ("anthropic", &between_tools[..], "none"),
        ("anthropic", &explicit_effort[..], "low"),
        ("gemini", &gemini[..], "none"),
    ] {
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body, 9).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
        let sent = json_body(&upstream.captured()[0]);
        assert_eq!(sent["reasoning"]["effort"], effort, "{protocol}: {sent}");
    }
}

/// A replayed turn stays with the caller and the credential that produced it: another caller,
/// or the same caller on another credential, with the same Claude Code session gets none of
/// its reasoning.
#[tokio::test]
async fn replay_stays_with_its_caller_and_credential() {
    let first =
        br#"{"model":"client-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let next = br#"{"model":"client-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"more"}]}"#;
    let replies = [
        Reply::sse(reasoning_turn()),
        Reply::sse(sse()),
        Reply::sse(sse()),
        Reply::sse(sse()),
    ];
    let upstream = StreamUpstream::start(replies).await;
    let streams = Streams::new();
    let executor = executor();
    let mut owner = exchange(&upstream);
    owner
        .headers
        .insert("x-claude-code-session-id", HeaderValue::from_static("cc-1"));
    let mut other_caller = exchange(&upstream);
    other_caller.headers = owner.headers.clone();
    other_caller.caller.principal = "sk-client-other".into();
    let mut other_credential = exchange(&upstream);
    other_credential.headers = owner.headers.clone();
    other_credential.credential = crate::support::credential("codex", &upstream.url(), "sk-other");
    // File-backed ids keep their whitespace: this is another credential.
    other_credential.credential.id = format!(" {}", owner.credential.id);
    for (exchange, body) in [
        (&owner, &first[..]),
        (&other_caller, &next[..]),
        (&other_credential, &next[..]),
        (&owner, &next[..]),
    ] {
        let (started, id, _request) = run_on(
            (&executor, None),
            &streams,
            exchange,
            "anthropic",
            Operation::Generate,
            body,
            64,
        )
        .await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
    }
    let reasoning = |index: usize| {
        let sent = json_body(&upstream.captured()[index]);
        sent["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "reasoning")
    };
    assert!(!reasoning(1), "another caller");
    assert!(!reasoning(2), "another credential");
    assert!(reasoning(3), "the owner still gets its turn back");
}

async fn supported_option(key: &str, value: serde_json::Value, tools: bool, protocol: &str) {
    for (stream, siwc) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut body = serde_json::json!({"model":"client-model","stream":stream,"input":"hi",
            "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]});
        if !tools {
            body.as_object_mut().unwrap().remove("tools");
        }
        if protocol == "chat" {
            body.as_object_mut().unwrap().remove("input");
            body["messages"] = serde_json::json!([{"role":"user","content":"hi"}]);
            if tools {
                body["tools"] = serde_json::json!([{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]);
            }
        }
        body[key] = value.clone();
        let body = serde_json::to_vec(&body).unwrap();
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
        if siwc {
            exchange.credential.metadata.insert("use_siwc".into(), true.into());
            exchange
                .credential
                .metadata
                .insert("siwc".into(), serde_json::json!({"access_token":"fake-siwc"}));
        }
        let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, &body, 9).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
        let captured = upstream.captured();
        let token = if siwc { "Bearer fake-siwc" } else { "Bearer sk-up" };
        assert_eq!(captured[0].header("authorization"), Some(token), "stream {stream}");
        let sent = json_body(&captured[0]);
        if key == "include" {
            let include = sent[key].as_array().unwrap();
            assert!(include.contains(&value[0]), "{sent}");
            assert!(
                include.contains(&serde_json::json!("reasoning.encrypted_content")),
                "{sent}"
            );
        } else {
            assert_eq!(sent[key], value, "stream {stream}: {sent}");
        }
    }
}

#[tokio::test]
async fn c4_prompt_cache_options() {
    supported_option(
        "prompt_cache_options",
        serde_json::json!({"ttl":"24h"}),
        true,
        "responses",
    )
    .await;
}

#[tokio::test]
async fn c5_output_encrypted_content() {
    supported_option(
        "include",
        serde_json::json!(["output.encrypted_content"]),
        true,
        "responses",
    )
    .await;
}

#[tokio::test]
async fn c6_explicit_parallel_false() {
    for protocol in ["responses", "chat"] {
        for tools in [true, false] {
            supported_option("parallel_tool_calls", serde_json::json!(false), tools, protocol).await;
        }
    }
}

#[tokio::test]
async fn c8_buffered_reasoning_summary_delivery() {
    supported_option(
        "stream_options",
        serde_json::json!({"reasoning_summary_delivery":"sequential_cutoff"}),
        true,
        "responses",
    )
    .await;
}

#[tokio::test]
async fn c11_incomplete_turns_never_enter_reasoning_replay() {
    let first =
        br#"{"model":"client-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let next = br#"{"model":"client-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"more"}]}"#;
    let upstream = StreamUpstream::start([
        Reply::sse(reasoning_turn().replace("completed", "incomplete")),
        Reply::sse(sse()),
    ])
    .await;
    let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
    exchange.headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static("incomplete-session"),
    );
    let executor = executor();
    for body in [&first[..], &next[..]] {
        let on = (&executor, None);
        let (started, id, _request) = run_on(on, &streams, &exchange, "anthropic", Operation::Generate, body, 64).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
    }
    let captured = upstream.captured();
    assert_eq!(captured.len(), 2);
    let sent = json_body(&captured[1]);
    assert!(
        sent["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "reasoning"),
        "{sent}"
    );
}
