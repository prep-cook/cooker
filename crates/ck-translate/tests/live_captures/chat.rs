//! Chat client regressions from the live captures; `run` and the fixtures are the parent's.

use super::*;

#[test]
fn chat_sends_the_role_once_in_the_first_chunk_of_a_choice() {
    for (source, name) in [
        (Source::Responses, "relay-medium-resp-reason1.sse"),
        (Source::Chat, "relay-chat-tools1.sse"),
        (Source::Anthropic, "a2_tools_t1_stream.sse"),
    ] {
        let input = fixture(name);
        let streamed = run(source, BodyMode::Streaming, &input, Client::Chat, BodyMode::Streaming);
        let deltas: Vec<Value> = events(&streamed)
            .into_iter()
            .filter_map(|event| event["choices"].get(0).map(|choice| choice["delta"].clone()))
            .collect();
        let roles: Vec<usize> = (0..deltas.len()).filter(|&i| deltas[i].get("role").is_some()).collect();
        assert_eq!(roles, [0], "{name}: {deltas:?}");
        assert_eq!(deltas[0]["role"], "assistant", "{name}");
        let buffered = run(source, BodyMode::Streaming, &input, Client::Chat, BodyMode::Buffered);
        let buffered: Value = serde_json::from_slice(&buffered).unwrap();
        assert_eq!(
            buffered["choices"][0]["message"]["role"], "assistant",
            "{name}: {buffered}"
        );
    }
}

#[test]
fn chat_tool_call_from_responses_takes_the_call_id() {
    let input = fixture("relay-resp-func1.sse");
    let call = "call_1a3425a5046f46e085ecc0bb2612582b";
    let buffered = run(
        Source::Responses,
        BodyMode::Streaming,
        &input,
        Client::Chat,
        BodyMode::Buffered,
    );
    let buffered: Value = serde_json::from_slice(&buffered).unwrap();
    assert_eq!(
        buffered["choices"][0]["message"]["tool_calls"][0]["id"], call,
        "{buffered}"
    );
    let streamed = run(
        Source::Responses,
        BodyMode::Streaming,
        &input,
        Client::Chat,
        BodyMode::Streaming,
    );
    let ids: Vec<Value> = events(&streamed)
        .iter()
        .filter_map(|event| event["choices"][0]["delta"]["tool_calls"][0].get("id").cloned())
        .collect();
    assert_eq!(ids, [call]);
}

/// The deltas of a Chat stream's first choice, and the positions of those carrying a `role`.
fn chat_deltas(raw: &[u8]) -> (Vec<Value>, Vec<usize>) {
    let deltas: Vec<Value> = events(raw)
        .into_iter()
        .filter_map(|event| event["choices"].get(0).map(|choice| choice["delta"].clone()))
        .collect();
    let roles = (0..deltas.len()).filter(|&i| deltas[i].get("role").is_some()).collect();
    (deltas, roles)
}

#[test]
fn chat_first_delta_with_a_null_role_carries_the_assistant_role() {
    let input = concat!(
        "data: {\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":null}}]}\n\n",
        "data: {\"id\":\"chatcmpl-review\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let streamed = run(
        Source::Chat,
        BodyMode::Streaming,
        input.as_bytes(),
        Client::Chat,
        BodyMode::Streaming,
    );
    let (deltas, roles) = chat_deltas(&streamed);
    assert_eq!(roles, [0], "{deltas:?}");
    assert_eq!(deltas[0]["role"], "assistant", "{deltas:?}");
}

#[test]
fn chat_role_from_a_buffered_audio_message_leads_however_the_body_is_split() {
    let input = br#"{"id":"chatcmpl-review","model":"model","created":1,"object":"chat.completion","choices":[{"index":0,"message":{"audio":{"data":"","id":"audio-review","expires_at":1,"transcript":""},"role":"assistant"},"finish_reason":"stop"}]}"#;
    for fragment in [1, 37] {
        let streamed = run_in(
            fragment,
            Source::Chat,
            BodyMode::Buffered,
            input,
            Client::Chat,
            BodyMode::Streaming,
        );
        let (deltas, roles) = chat_deltas(&streamed);
        assert_eq!(roles, [0], "{fragment}: {deltas:?}");
        assert_eq!(deltas[0]["role"], "assistant", "{fragment}: {deltas:?}");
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
