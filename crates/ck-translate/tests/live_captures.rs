//! Regressions from real upstream captures (2026-11-15 live tests). Each fixture under
//! `fixtures/live/` is a recorded response body; the Responses stream drops one trailing blank line.

#[path = "live_captures/chat.rs"]
mod chat;
#[allow(dead_code)]
#[path = "semantic/mod.rs"]
mod semantic;

use ck_provider::codec;
use ck_translate::{anthropic, gemini};
use codec::{
    BodyMode, Operation, ResponseEgress, ResponseIngress,
    event::{Direction, Identity, LocalId},
};
use semantic::Mapped;
use serde_json::{Value, json};
use std::task::Poll;

fn identity() -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction: Direction::Response,
    }
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/live/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// Upstream protocol of a fixture.
#[derive(Clone, Copy)]
enum Source {
    Anthropic,
    Chat,
    Responses,
}

/// Client egress under test.
#[derive(Clone, Copy)]
enum Client {
    Anthropic,
    Chat,
    Gemini,
}

/// Feeds an ingress one fragment, or finishes it on `None`.
type Feed = Box<dyn FnMut(&mut ck_stream::Writer, Option<&[u8]>)>;

/// Translates `input` from `source` to `client` in 13-byte fragments and returns the client bytes.
fn run(source: Source, upstream: BodyMode, input: &[u8], client: Client, mode: BodyMode) -> Vec<u8> {
    run_in(13, source, upstream, input, client, mode)
}

/// [`run`] with `fragment`-byte fragments.
fn run_in(
    fragment: usize,
    source: Source,
    upstream: BodyMode,
    input: &[u8],
    client: Client,
    mode: BodyMode,
) -> Vec<u8> {
    let mut m = Mapped::new();
    let (op, limit) = (Operation::Generate, 1 << 20);
    let mut ingress: Feed = match source {
        Source::Anthropic => {
            let mut i =
                ck_provider::codec::anthropic::response::Ingress::new(&mut m.writer, identity(), op, upstream, limit)
                    .unwrap();
            Box::new(move |w, chunk| match chunk {
                Some(chunk) => i.advance(w, chunk).unwrap(),
                None => i.finish(w).unwrap(),
            })
        }
        Source::Chat => {
            let mut i =
                codec::chat::response::Ingress::new(&mut m.writer, &m.store, identity(), op, upstream, limit).unwrap();
            Box::new(move |w, chunk| match chunk {
                Some(chunk) => i.advance(w, chunk).unwrap(),
                None => i.finish(w).unwrap(),
            })
        }
        Source::Responses => {
            let mut i =
                ck_provider::codec::responses::response::Ingress::new(&mut m.writer, identity(), op, upstream, limit)
                    .unwrap();
            Box::new(move |w, chunk| match chunk {
                Some(chunk) => i.advance(w, chunk).unwrap(),
                None => i.finish(w).unwrap(),
            })
        }
    };
    let mut egress: Box<dyn Egress> = match client {
        Client::Anthropic => {
            Box::new(anthropic::egress::Egress::new(&mut m.writer, identity(), op, mode, |_| {}).unwrap())
        }
        Client::Chat => Box::new(
            ck_translate::chat::egress::Egress::new(&mut m.writer, identity(), op, mode, true, |_| {}).unwrap(),
        ),
        Client::Gemini => Box::new(gemini::egress::Egress::new(&mut m.writer, identity(), op, mode, |_| {}).unwrap()),
    };
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    let mut output = Vec::new();
    for chunk in input.chunks(fragment).map(Some).chain([None]) {
        ingress(&mut m.writer, chunk);
        while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
            egress.advance(&mut m.writer, lease, &mut output);
        }
    }
    egress.finish();
    output
}

/// Object-safe view of a response egress that appends its output to a buffer.
trait Egress {
    fn advance(&mut self, writer: &mut ck_stream::Writer, lease: ck_stream::Lease, output: &mut Vec<u8>);
    fn finish(&mut self);
}
impl<E: ResponseEgress> Egress for E {
    fn advance(&mut self, writer: &mut ck_stream::Writer, lease: ck_stream::Lease, output: &mut Vec<u8>) {
        ResponseEgress::advance(self, writer, lease, |part| {
            let start = output.len();
            while output.len() - start < part.len() {
                output.extend_from_slice(part.chunk(output.len() - start).unwrap());
            }
            Ok(())
        })
        .unwrap();
    }
    fn finish(&mut self) {
        ResponseEgress::finish(self).unwrap();
    }
}

/// The JSON payloads of an SSE body.
fn events(raw: &[u8]) -> Vec<Value> {
    std::str::from_utf8(raw)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:")))
        .filter_map(|line| serde_json::from_str(line.trim()).ok())
        .collect()
}

/// The message an official SDK accumulates from a Messages stream: deltas append text, thinking
/// and tool JSON, and a `signature_delta` replaces the signature.
fn accumulate(raw: &[u8]) -> Value {
    let mut message = Value::Null;
    let mut json = Vec::new();
    for event in events(raw) {
        match event["type"].as_str().unwrap() {
            "message_start" => message = event["message"].clone(),
            "content_block_start" => {
                message["content"]
                    .as_array_mut()
                    .unwrap()
                    .push(event["content_block"].clone());
                json.push(String::new());
            }
            "content_block_delta" => {
                let index = event["index"].as_u64().unwrap() as usize;
                let block = &mut message["content"][index];
                let delta = &event["delta"];
                match delta["type"].as_str().unwrap() {
                    "signature_delta" => block["signature"] = delta["signature"].clone(),
                    "input_json_delta" => json[index].push_str(delta["partial_json"].as_str().unwrap()),
                    kind => {
                        let field = if kind == "text_delta" { "text" } else { "thinking" };
                        let text = block[field].as_str().unwrap_or_default().to_owned();
                        block[field] = json!(text + delta[field].as_str().unwrap());
                    }
                }
            }
            "content_block_stop" => {
                let index = event["index"].as_u64().unwrap() as usize;
                if !json[index].is_empty() {
                    message["content"][index]["input"] = serde_json::from_str(&json[index]).unwrap();
                }
            }
            _ => {}
        }
    }
    message
}

#[test]
fn streamed_tool_use_with_an_empty_first_fragment_translates() {
    for name in ["a2_tools_t1_stream.sse", "b3_think_stream.sse"] {
        let input = fixture(name);
        let buffered = run(
            Source::Anthropic,
            BodyMode::Streaming,
            &input,
            Client::Anthropic,
            BodyMode::Buffered,
        );
        let text = std::str::from_utf8(&buffered).unwrap();
        assert_eq!(text.matches("\"input\"").count(), 1, "{name}: {text}");
        let buffered: Value = serde_json::from_slice(&buffered).unwrap();
        let streamed = accumulate(&input);
        assert_eq!(buffered["content"], streamed["content"], "{name}");
        let tool = streamed["content"].as_array().unwrap().last().unwrap();
        assert_eq!(tool["type"], "tool_use");
        assert!(tool["input"].as_object().is_some_and(|input| !input.is_empty()));
    }
}

#[test]
fn streamed_replay_keeps_the_signature_and_sends_no_empty_delta() {
    for name in ["a2_tools_t1_stream.sse", "b3_think_stream.sse"] {
        let input = fixture(name);
        let output = run(
            Source::Anthropic,
            BodyMode::Streaming,
            &input,
            Client::Anthropic,
            BodyMode::Streaming,
        );
        assert_eq!(accumulate(&output)["content"], accumulate(&input)["content"], "{name}");
        for event in events(&output) {
            for field in ["text", "thinking", "signature", "partial_json"] {
                assert_ne!(event["delta"][field], "", "{name}: {event}");
            }
            if event["content_block"]["type"] == "tool_use" {
                assert_eq!(event["content_block"]["input"], json!({}), "{name}");
            }
        }
    }
}

#[test]
fn buffered_body_from_a_stream_writes_finish_members_once() {
    let output = run(
        Source::Anthropic,
        BodyMode::Streaming,
        &fixture("a1b_chat_stream.sse"),
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let text = std::str::from_utf8(&output).unwrap();
    for key in ["\"container\"", "\"stop_details\""] {
        assert_eq!(text.matches(key).count(), 1, "{text}");
    }
    // The message_delta value replaces the message_start one, also after a leading ping.
    let rows = [
        json!({"type":"ping"}),
        json!({"type":"message_start","message":{"id":"m","model":"c","role":"assistant","content":[],"stop_details":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal"}},"usage":{"output_tokens":0}}),
        json!({"type":"message_stop"}),
    ];
    let input: String = rows
        .iter()
        .map(|r| format!("event: {}\ndata: {r}\n\n", r["type"].as_str().unwrap()))
        .collect();
    let output = run(
        Source::Anthropic,
        BodyMode::Streaming,
        input.as_bytes(),
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let text = std::str::from_utf8(&output).unwrap();
    assert_eq!(text.matches("\"stop_details\"").count(), 1, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap()["stop_details"],
        json!({"type":"refusal"})
    );
}

#[test]
fn chat_message_from_a_buffered_anthropic_body_has_a_role() {
    let input = fixture("a1b_chat_nonstream.json");
    let buffered = run(
        Source::Anthropic,
        BodyMode::Buffered,
        &input,
        Client::Chat,
        BodyMode::Buffered,
    );
    let buffered: Value = serde_json::from_slice(&buffered).unwrap();
    assert_eq!(buffered["choices"][0]["message"]["role"], "assistant", "{buffered}");
    let streamed = run(
        Source::Anthropic,
        BodyMode::Buffered,
        &input,
        Client::Chat,
        BodyMode::Streaming,
    );
    let first = &events(&streamed)[0];
    assert_eq!(first["choices"][0]["delta"]["role"], "assistant", "{first}");
}

#[test]
fn chat_usage_uses_chat_count_names_with_reasoning_and_cache_details() {
    for (source, upstream, name, (prompt, completion, reasoning)) in [
        (
            Source::Anthropic,
            BodyMode::Buffered,
            "b3_think_nonstream.json",
            (447, 361, 229),
        ),
        (
            Source::Anthropic,
            BodyMode::Streaming,
            "b3_think_stream.sse",
            (447, 117, 42),
        ),
        (
            Source::Responses,
            BodyMode::Streaming,
            "relay-medium-resp-reason1.sse",
            (30, 191, 183),
        ),
        (
            Source::Responses,
            BodyMode::Buffered,
            "relay-chat2resp.json",
            (19, 11, 0),
        ),
    ] {
        let output = run(source, upstream, &fixture(name), Client::Chat, BodyMode::Buffered);
        let usage = &serde_json::from_slice::<Value>(&output).unwrap()["usage"];
        assert_eq!(usage["prompt_tokens"], prompt, "{name}: {usage}");
        assert_eq!(usage["completion_tokens"], completion, "{name}: {usage}");
        assert_eq!(usage["total_tokens"], prompt + completion, "{name}: {usage}");
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 0, "{name}: {usage}");
        assert_eq!(
            usage["completion_tokens_details"]["reasoning_tokens"], reasoning,
            "{name}: {usage}"
        );
        for native in [
            "input_tokens",
            "output_tokens",
            "input_tokens_details",
            "output_tokens_details",
        ] {
            assert!(usage.get(native).is_none(), "{name}: {usage}");
        }
    }
}

#[test]
fn gemini_usage_reports_candidates_with_or_without_thoughts() {
    let thinking = run(
        Source::Anthropic,
        BodyMode::Buffered,
        &fixture("b3_think_nonstream.json"),
        Client::Gemini,
        BodyMode::Buffered,
    );
    let usage = &serde_json::from_slice::<Value>(&thinking).unwrap()["usageMetadata"];
    assert_eq!(usage["candidatesTokenCount"], 361 - 229, "{usage}");
    assert_eq!(usage["thoughtsTokenCount"], 229, "{usage}");
    let body = json!({"id":"m","model":"c","type":"message","role":"assistant","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}});
    let plain = run(
        Source::Anthropic,
        BodyMode::Buffered,
        &serde_json::to_vec(&body).unwrap(),
        Client::Gemini,
        BodyMode::Buffered,
    );
    let usage = &serde_json::from_slice::<Value>(&plain).unwrap()["usageMetadata"];
    assert_eq!(usage["candidatesTokenCount"], 2, "{usage}");
}

#[test]
fn anthropic_input_tokens_count_an_unreported_cache_write_as_zero() {
    let output = run(
        Source::Chat,
        BodyMode::Buffered,
        &fixture("ds-chat-text.json"),
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let usage = &serde_json::from_slice::<Value>(&output).unwrap()["usage"];
    assert_eq!(usage["input_tokens"], 48, "{usage}");
    let body = json!({"id":"r","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"x"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}});
    let output = run(
        Source::Chat,
        BodyMode::Buffered,
        &serde_json::to_vec(&body).unwrap(),
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let usage = &serde_json::from_slice::<Value>(&output).unwrap()["usage"];
    assert_eq!(usage["input_tokens"], 10, "{usage}");
}

#[test]
fn responses_reasoning_summary_becomes_a_thinking_block() {
    let input = fixture("relay-medium-resp-reason1.sse");
    let buffered = run(
        Source::Responses,
        BodyMode::Streaming,
        &input,
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let buffered: Value = serde_json::from_slice(&buffered).unwrap();
    let streamed = run(
        Source::Responses,
        BodyMode::Streaming,
        &input,
        Client::Anthropic,
        BodyMode::Streaming,
    );
    for content in [&buffered["content"], &accumulate(&streamed)["content"]] {
        let blocks = content.as_array().unwrap();
        assert!(blocks.iter().all(|b| b["type"] != "opaque"), "{content}");
        assert_eq!(blocks[0]["type"], "thinking", "{content}");
        assert!(
            blocks[0]["thinking"].as_str().unwrap().contains("Verifying"),
            "{content}"
        );
    }
}

#[test]
fn chat_usage_counts_an_omitted_anthropic_cache_component_as_zero() {
    for (cache, prompt) in [
        (json!({"cache_read_input_tokens":7}), 17),
        (json!({"cache_creation_input_tokens":4}), 14),
        (json!({}), 10),
    ] {
        let mut usage = json!({"input_tokens":10,"output_tokens":5});
        usage
            .as_object_mut()
            .unwrap()
            .extend(cache.as_object().unwrap().clone());
        let body = json!({"id":"m","model":"c","type":"message","role":"assistant","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":usage});
        let output = run(
            Source::Anthropic,
            BodyMode::Buffered,
            &serde_json::to_vec(&body).unwrap(),
            Client::Chat,
            BodyMode::Buffered,
        );
        let usage = &serde_json::from_slice::<Value>(&output).unwrap()["usage"];
        assert_eq!(usage["prompt_tokens"], prompt, "{usage}");
        assert_eq!(usage["completion_tokens"], 5, "{usage}");
        assert_eq!(usage["total_tokens"], prompt + 5, "{usage}");
        assert_eq!(
            usage["prompt_tokens_details"]["cached_tokens"], cache["cache_read_input_tokens"],
            "{usage}"
        );
    }
}

#[test]
fn messages_usage_defaults_missing_output_tokens_to_zero() {
    let input = br#"{"id":"r","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"x"},"finish_reason":"stop"}],"usage":{"prompt_tokens":9}}"#;
    let render = |mode| run(Source::Chat, BodyMode::Buffered, input, Client::Anthropic, mode);
    let message: Value = serde_json::from_slice(&render(BodyMode::Buffered)).unwrap();
    let rows = events(&render(BodyMode::Streaming));
    let delta = rows.iter().find(|row| row["type"] == "message_delta").unwrap();
    let expected = json!({"input_tokens":9,"output_tokens":0});
    assert_eq!([&message["usage"], &delta["usage"]], [&expected, &expected]);
}

#[test]
fn message_start_always_carries_token_counts() {
    for (source, upstream, name) in [
        (Source::Chat, BodyMode::Buffered, "ds-chat-text.json"),
        (Source::Responses, BodyMode::Streaming, "relay-medium-resp-reason1.sse"),
    ] {
        let output = run(source, upstream, &fixture(name), Client::Anthropic, BodyMode::Streaming);
        let events = events(&output);
        let usage = &events[0]["message"]["usage"];
        assert!(
            usage["input_tokens"].is_u64() && usage["output_tokens"].is_u64(),
            "{name}: {usage}"
        );
        let delta = events.iter().rfind(|e| e["type"] == "message_delta").unwrap();
        assert!(delta["usage"]["output_tokens"].as_u64() > Some(0), "{name}: {delta}");
    }
}

#[test]
fn messages_thinking_carries_only_the_final_responses_signature() {
    for (source, upstream, name) in [
        (Source::Chat, BodyMode::Buffered, "ds-chat-text.json"),
        (Source::Responses, BodyMode::Streaming, "relay-medium-resp-reason1.sse"),
    ] {
        let input = fixture(name);
        let expected = events(&input)
            .into_iter()
            .find(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "reasoning")
            .map(|e| e["item"]["encrypted_content"].clone());
        let buffered = run(source, upstream, &input, Client::Anthropic, BodyMode::Buffered);
        let buffered: Value = serde_json::from_slice(&buffered).unwrap();
        assert_eq!(
            buffered["content"][0]["signature"],
            expected.clone().unwrap_or(json!("")),
            "{name}"
        );
        let streamed = run(source, upstream, &input, Client::Anthropic, BodyMode::Streaming);
        let events = events(&streamed);
        let start = events.iter().find(|e| e["type"] == "content_block_start").unwrap();
        assert_eq!(
            start["content_block"],
            json!({"type":"thinking","thinking":"","signature":""}),
            "{name}"
        );
        let signatures: Vec<_> = events.iter().filter_map(|e| e["delta"].get("signature")).collect();
        assert_eq!(signatures, expected.iter().collect::<Vec<_>>(), "{name}");
    }
}

#[test]
fn empty_chat_content_beside_tool_calls_writes_no_text_block() {
    let body = json!({"id":"c","object":"chat.completion","created":1,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"f","arguments":"{\"a\":1}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}});
    let input = serde_json::to_vec(&body).unwrap();
    let buffered = run(
        Source::Chat,
        BodyMode::Buffered,
        &input,
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let buffered: Value = serde_json::from_slice(&buffered).unwrap();
    let streamed = run(
        Source::Chat,
        BodyMode::Buffered,
        &input,
        Client::Anthropic,
        BodyMode::Streaming,
    );
    for content in [&buffered["content"], &accumulate(&streamed)["content"]] {
        assert_eq!(
            content,
            &json!([{"type":"tool_use","id":"call_1","name":"f","input":{"a":1}}]),
            "{content}"
        );
    }
}

#[test]
fn responses_function_call_keeps_its_call_id() {
    let body = json!({"id":"resp_1","object":"response","created_at":1,"model":"m","status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"f","arguments":"{}","status":"completed"}],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}});
    let input = serde_json::to_vec(&body).unwrap();
    let buffered = run(
        Source::Responses,
        BodyMode::Buffered,
        &input,
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let buffered: Value = serde_json::from_slice(&buffered).unwrap();
    let streamed = run(
        Source::Responses,
        BodyMode::Buffered,
        &input,
        Client::Anthropic,
        BodyMode::Streaming,
    );
    for content in [&buffered["content"], &accumulate(&streamed)["content"]] {
        assert_eq!(content[0]["id"], "call_1", "{content}");
    }
}

#[test]
fn buffered_content_follows_the_streamed_block_order() {
    let mut input = Vec::new();
    for (delta, finish) in [
        (json!({"role":"assistant","content":""}), Value::Null),
        (json!({"reasoning_content":"reason"}), Value::Null),
        (json!({"content":"answer"}), Value::Null),
        (json!({}), json!("stop")),
    ] {
        let chunk = json!({"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        input.extend_from_slice(format!("data: {chunk}\n\n").as_bytes());
    }
    input.extend_from_slice(b"data: [DONE]\n\n");
    let buffered = run(
        Source::Chat,
        BodyMode::Streaming,
        &input,
        Client::Anthropic,
        BodyMode::Buffered,
    );
    let buffered: Value = serde_json::from_slice(&buffered).unwrap();
    let streamed = run(
        Source::Chat,
        BodyMode::Streaming,
        &input,
        Client::Anthropic,
        BodyMode::Streaming,
    );
    let expected = json!([{"type":"thinking","thinking":"reason","signature":""},{"type":"text","text":"answer"}]);
    assert_eq!(buffered["content"], expected);
    assert_eq!(accumulate(&streamed)["content"], expected);
}
