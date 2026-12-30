use super::*;

fn whole_chat(protocol: &str, body: Value) -> Value {
    let mut m = Mapped::new();
    let mode = BodyMode::Buffered;
    let egress = chat_client(&mut m, mode);
    let body = body.to_string();
    let output = match protocol {
        "claude" => {
            let ingress = ingress!(m, anthropic, mode);
            answer(&mut m, ingress, &body, egress)
        }
        "responses" => {
            let ingress = ingress!(m, responses, mode);
            answer(&mut m, ingress, &body, egress)
        }
        "gemini" => {
            let ingress = ingress!(m, gemini, mode);
            answer(&mut m, ingress, &body, egress)
        }
        "chat" => {
            let ingress = chat_upstream(&mut m, mode);
            answer(&mut m, ingress, &body, egress)
        }
        _ => unreachable!(),
    };
    serde_json::from_str(&output).unwrap()
}

fn claude(content: Value, stop: &str) -> Value {
    json!({"id":"r","type":"message","role":"assistant","model":"m","content":content,
        "stop_reason":stop,"usage":{"input_tokens":1,"output_tokens":5}})
}

#[test]
fn whole_chat_without_text_has_null_content() {
    let tool = json!({"type":"tool_use","id":"c1","name":"f","input":{}});
    let call = json!({"type":"function_call","id":"i","call_id":"c1","name":"f","arguments":"{}","status":"completed"});
    let part = json!({"functionCall":{"name":"f","args":{}}});
    let cases = [
        (
            "claude",
            claude(
                json!([{"type":"thinking","thinking":"","signature":"signed"}]),
                "max_tokens",
            ),
            "length",
        ),
        ("claude", claude(json!([tool]), "tool_use"), "tool_calls"),
        ("claude", claude(json!([]), "end_turn"), "stop"),
        ("claude", claude(json!([{"type":"text","text":""}]), "end_turn"), "stop"),
        (
            "responses",
            json!({"id":"resp_a","object":"response","model":"m","created_at":1,"status":"completed","output":[call]}),
            "tool_calls",
        ),
        (
            "gemini",
            json!({"responseId":"r","modelVersion":"m","candidates":[{"index":0,"content":{"role":"model","parts":[part]},"finishReason":"STOP"}]}),
            "tool_calls",
        ),
    ];
    let cases_len = cases.len();
    let actual: Vec<_> = cases
        .into_iter()
        .map(|(protocol, input, finish)| {
            let out = whole_chat(protocol, input);
            let choice = &out["choices"][0];
            assert_eq!(choice["finish_reason"], finish, "{protocol}: {out}");
            let message = &choice["message"];
            if finish == "tool_calls" {
                assert_eq!(message["tool_calls"][0]["function"]["name"], "f", "{protocol}: {out}");
            }
            (
                message.get("content").cloned(),
                message.get("reasoning_content").cloned(),
            )
        })
        .collect();
    assert_eq!(actual, vec![(Some(Value::Null), None); cases_len]);
}

#[test]
fn whole_chat_keeps_text_and_reasoning() {
    let thought = json!({"type":"thinking","thinking":"ponder","signature":"signed"});
    let text = json!({"type":"text","text":"hello"});
    for (blocks, content) in [
        (json!([thought]), Value::Null),
        (json!([thought, text]), json!("hello")),
    ] {
        let out = whole_chat("claude", claude(blocks, "end_turn"));
        let message = &out["choices"][0]["message"];
        assert_eq!(message.get("content"), Some(&content));
        assert_eq!(message["reasoning_content"], "ponder");
    }
}

#[test]
fn whole_chat_native_message_keeps_missing_content() {
    let message = json!({"role":"assistant","reasoning_content":"ponder"});
    let out = whole_chat(
        "chat",
        json!({"id":"r","model":"m","choices":[{"index":0,"message":message,"finish_reason":"length"}]}),
    );
    assert_eq!(out["choices"][0]["message"], message);
}
