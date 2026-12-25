//! The turn after a tool call as Codex CLI replays it, at providers that are not Responses.
use super::*;

const GEMINI: &str = r#"{"responseId":"r1","modelVersion":"gemini-2.5-flash","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;

/// The history of a finished call: reasoning with a null member, the call, an empty message
/// and the output.
fn second_turn(model: &str) -> String {
    json!({"model":model,"stream":true,"store":false,"include":["reasoning.encrypted_content"],
        "instructions":"You are Codex.",
        "input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"list the files"}]},
            {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"Run ls."}],"encrypted_content":null},
            {"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"ls\"}","call_id":"call_1"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":""}]},
            {"type":"function_call_output","call_id":"call_1","output":"a.txt"}],
        "tools":[{"type":"function","name":"exec_command","strict":false,
            "parameters":{"type":"object","properties":{"cmd":{"type":"string"}},"required":["cmd"]}}],
        "tool_choice":"auto"})
    .to_string()
}

#[test]
fn codex_goes_on_after_a_tool_call_at_gemini_and_chat() {
    let gemini = Mock::start(vec![Reply::Sse {
        events: vec![GEMINI.into()],
        hold_before: None,
        truncate: false,
    }]);
    // The Chat provider has no Responses endpoint.
    let chat = Mock::start(vec![Reply::Json(404, "not found".into()), sse(Some(7))]);
    let service = serve(
        &format!(
            "{}  gemini:\n    - name: google\n      base-url: {}\n      keys:\n        - api-key: AIza-fake-upstream\n      models:\n        - name: gemini-2.5-flash\n          alias: google-model\n          force-mapping: true\n",
            upstreams(&[up_a(&chat)]),
            gemini.base_url().trim_end_matches("/v1"),
        ),
        100,
    );
    let mut sent = Vec::new();
    for (model, mock) in [("google-model", &gemini), ("fast", &chat)] {
        let body = second_turn(model);
        let reply = http::post_to(service.port, "/v1/responses", Some(CLIENT_KEY), &[], &body);
        assert_eq!(reply.status, 200, "{model}: {}\n{}", reply.body, service.log());
        assert!(reply.body.contains("response.completed"), "{model}: {}", reply.body);
        sent.push(upstream_body(mock.seen().last().unwrap()));
    }
    let turns = &sent[0]["contents"];
    assert_eq!(turns.as_array().unwrap().len(), 3, "{turns}");
    let call = turns[1]["parts"].as_array().unwrap();
    assert_eq!(call.len(), 1, "{turns}");
    assert_eq!(call[0]["functionCall"]["name"], "exec_command", "{turns}");
    let result = &turns[2]["parts"][0]["functionResponse"];
    assert_eq!(result["response"], json!({"result":"a.txt"}), "{turns}");
    let messages = &sent[1]["messages"];
    let roles: Vec<_> = messages.as_array().unwrap().iter().map(|m| &m["role"]).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"], "{messages}");
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1", "{messages}");
    assert_eq!(messages[3]["tool_call_id"], "call_1", "{messages}");
    assert_eq!(messages[3]["content"], "a.txt", "{messages}");
}
