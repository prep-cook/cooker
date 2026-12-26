//! An image that a Codex model draws beside its text, at clients of the other protocols.
use super::*;
use serde_json::Value;

const MODEL: &str = "gpt-5.4";
const IMAGE: &str = "AAEC";

fn codex(mock: &Mock) -> Service {
    serve(
        &format!(
            "api-keys:\n  codex:\n  - name: codex-1\n    base-url: {}\n    models:\n      - name: {MODEL}\n    keys:\n      - api-key: {UPSTREAM_KEY}\n",
            mock.base_url()
        ),
        100_000,
    )
}

/// A Codex answer of a text, an image and a text.
fn drawn() -> Reply {
    let text = |id: &str, text: &str| {
        json!({"type":"message","id":id,"status":"completed","role":"assistant",
            "content":[{"type":"output_text","text":text,"annotations":[]}]})
    };
    let items = [
        text("msg_1", "a cat: "),
        json!({"type":"image_generation_call","id":"ig_1","status":"completed","output_format":"png","result":IMAGE}),
        text("msg_2", "done"),
    ];
    let response = json!({"id":"up_1","object":"response","created_at":1,"model":MODEL,"status":"completed",
        "output":items,"usage":{"input_tokens":5,"output_tokens":6,"total_tokens":11}});
    let mut events = vec![
        json!({"type":"response.created",
            "response":{"id":"up_1","object":"response","created_at":1,"model":MODEL,"status":"in_progress"}})
        .to_string(),
    ];
    for (index, item) in items.iter().enumerate() {
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}).to_string());
    }
    events.push(json!({"type":"response.completed","response":response}).to_string());
    Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    }
}

/// Asks for a drawing at `path` and returns the JSON values of the answer: the body, or each
/// event of a stream. `end` is what a normal end of the answer says.
fn ask(path: &str, body: &Value, stream: bool, end: &str) -> Vec<Value> {
    let mock = Mock::start(vec![drawn()]);
    let service = codex(&mock);
    let reply = http::post_to(service.port, path, Some(CLIENT_KEY), &[], &body.to_string());
    assert_eq!(reply.status, 200, "{path}: {}", reply.body);
    assert!(reply.body.contains(end), "{path}: {}", reply.body);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "{path}");
    let sent = upstream_body(&seen[0]);
    let tools = sent["tools"].as_array().expect("tools");
    assert!(
        tools.iter().any(|tool| tool["type"] == "image_generation"),
        "{path}: {sent}"
    );
    if !stream {
        return vec![reply.json()];
    }
    let data = reply.body.lines().filter_map(|line| line.strip_prefix("data: "));
    data.filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

/// `pieces` without empty ones, with adjacent texts joined.
fn joined(pieces: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut joined: Vec<Value> = Vec::new();
    for piece in pieces {
        match (joined.last_mut(), piece) {
            (_, Value::Null) => (),
            (Some(Value::String(text)), Value::String(more)) => text.push_str(&more),
            (_, Value::String(text)) if text.is_empty() => (),
            (_, piece) => joined.push(piece),
        }
    }
    joined
}

fn messages(stream: bool) -> Value {
    json!({"model":MODEL,"max_tokens":64,"stream":stream,"messages":[{"role":"user","content":"draw a cat"}]})
}

#[test]
fn a_chat_client_gets_the_image_a_codex_model_draws() {
    let image = json!({"type":"image_url","index":0,"image_url":{"url":format!("data:image/png;base64,{IMAGE}")}});
    let end = r#""finish_reason":"stop""#;
    let whole = ask("/v1/chat/completions", &messages(false), false, end);
    let message = &whole[0]["choices"][0]["message"];
    assert_eq!(message["content"], "a cat: done", "{message}");
    assert_eq!(message["images"], json!([image]), "{message}");

    let chunks = ask("/v1/chat/completions", &messages(true), true, end);
    let mut pieces = Vec::new();
    for chunk in &chunks {
        let delta = &chunk["choices"][0]["delta"];
        pieces.push(delta["content"].clone());
        pieces.extend(delta["images"].as_array().into_iter().flatten().cloned());
    }
    assert_eq!(joined(pieces), [json!("a cat: "), image, json!("done")], "{chunks:?}");
}

#[test]
fn a_gemini_client_gets_the_image_a_codex_model_draws() {
    let image = json!({"inlineData":{"mimeType":"image/png","data":IMAGE}});
    let body = json!({"contents":[{"role":"user","parts":[{"text":"draw a cat"}]}]});
    for (method, stream) in [("generateContent", false), ("streamGenerateContent?alt=sse", true)] {
        let path = format!("/v1beta/models/{MODEL}:{method}");
        let records = ask(&path, &body, stream, r#""finishReason":"STOP""#);
        let parts = records
            .iter()
            .filter_map(|record| record["candidates"][0]["content"]["parts"].as_array())
            .flatten();
        let pieces = joined(parts.map(|part| part.get("text").unwrap_or(part).clone()));
        assert_eq!(pieces, [json!("a cat: "), image.clone(), json!("done")], "{records:?}");
    }
}

/// A Claude answer has no block for an image, so the text arrives without it.
#[test]
fn a_claude_client_gets_the_text_beside_the_image() {
    for stream in [false, true] {
        let records = ask("/v1/messages", &messages(stream), stream, r#""stop_reason":"end_turn""#);
        let texts: Vec<Value> = if stream {
            records.iter().map(|record| record["delta"]["text"].clone()).collect()
        } else {
            let blocks = records[0]["content"].as_array().unwrap();
            blocks.iter().map(|block| block["text"].clone()).collect()
        };
        assert_eq!(joined(texts), [json!("a cat: done")], "{records:?}");
        assert!(!json!(records).to_string().contains(IMAGE), "{records:?}");
    }
}
