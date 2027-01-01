//! Conversations with an Anthropic-compatible address that serves another maker's models.
use super::*;

/// One tool turn, as each protocol splits it, without the thinking that led to it.
fn history(route: &str) -> Value {
    match route {
        "chat" => json!({"model":"m", "max_completion_tokens":1024, "messages":[
            {"role":"user", "content":"Check."},
            {"role":"assistant", "content":"I will check.", "tool_calls":[
                {"type":"function", "id":"a", "function":{"name":"read", "arguments":"{}"}},
                {"type":"function", "id":"b", "function":{"name":"read", "arguments":"{}"}}]},
            {"role":"tool", "tool_call_id":"a", "content":"one"},
            {"role":"tool", "tool_call_id":"b", "content":"two"},
            {"role":"user", "content":"Continue."}]}),
        "responses" => json!({"model":"m", "max_output_tokens":1024, "input":[
            {"role":"user", "content":"Check."},
            {"role":"assistant", "content":[{"type":"output_text", "text":"I will check."}]},
            {"type":"function_call", "call_id":"a", "name":"read", "arguments":"{}"},
            {"type":"function_call", "call_id":"b", "name":"read", "arguments":"{}"},
            {"type":"function_call_output", "call_id":"a", "output":"one"},
            {"type":"function_call_output", "call_id":"b", "output":"two"},
            {"role":"user", "content":"Continue."}]}),
        "gemini" => json!({"generationConfig":{"maxOutputTokens":1024}, "contents":[
            {"role":"user", "parts":[{"text":"Check."}]},
            {"role":"model", "parts":[{"text":"I will check."}]},
            {"role":"model", "parts":[
                {"functionCall":{"id":"a", "name":"read", "args":{}}},
                {"functionCall":{"id":"b", "name":"read", "args":{}}}]},
            {"role":"user", "parts":[
                {"functionResponse":{"id":"a", "name":"read", "response":{"result":"one"}}},
                {"functionResponse":{"id":"b", "name":"read", "response":{"result":"two"}}},
                {"text":"Continue."}]}]}),
        _ => json!({"model":"m", "max_tokens":1024, "stream":true, "messages":[
            {"role":"user", "content":"Check."},
            {"role":"assistant", "content":[
                {"type":"redacted_thinking", "data":"eA=="}, {"type":"text", "text":"I will check."}]},
            {"role":"assistant", "content":[
                {"type":"tool_use", "id":"a", "name":"read", "input":{}},
                {"type":"tool_use", "id":"b", "name":"read", "input":{}}]},
            {"role":"user", "content":[
                {"type":"text", "text":"Continue."}, {"type":"tool_result", "tool_use_id":"a", "content":"one"}]},
            {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"b", "content":"two"}]}]}),
    }
}

/// `role: block types` of each message sent.
fn outline(sent: &Value) -> Vec<String> {
    let messages = sent["messages"].as_array().unwrap().iter();
    messages
        .map(|message| {
            let blocks = message["content"].as_array().unwrap().iter();
            let kinds: Vec<_> = blocks.map(|block| block["type"].as_str().unwrap()).collect();
            format!("{}: {}", message["role"].as_str().unwrap(), kinds.join(" "))
        })
        .collect()
}

/// The model as the registry lists it for a key group.
fn configured(exchange: &mut Exchange) {
    use ck_provider::registry::dynamic::Registry;
    let group = "{models: [{name: deepseek-flash}], keys: [{api-key: k}]}";
    let cfg = ck_config::Config::parse(&format!("api-keys: {{claude: [{group}]}}")).unwrap();
    let credentials = ck_provider::credentials::from_config(&cfg).into_iter().map(Arc::new);
    let registry = Registry::build(&cfg, &credentials.collect::<Vec<_>>());
    let spec = registry.info("deepseek-flash", None).unwrap();
    exchange.resolved_model = Some(ck_provider::exec::ResolvedModel {
        info: spec.to_info(),
        source: ck_provider::exec::ResolvedSource::ApiKey,
    });
}

#[tokio::test]
async fn a_tool_turn_reaches_deepseek_as_one_message_with_thinking() {
    for route in ["chat", "responses", "gemini", "anthropic"] {
        let sent = foreign_with(route, history(route), "deepseek-flash", configured).await;
        let turns = [
            "user: text",
            "assistant: thinking text tool_use tool_use",
            "user: tool_result tool_result text",
        ];
        assert_eq!(outline(&sent), turns, "{route}: {sent}");
        assert_eq!(
            sent["messages"][1]["content"][0],
            json!({"type":"thinking", "thinking":"", "signature":""})
        );
        assert_eq!(sent["messages"][2]["content"][1]["tool_use_id"], "b", "{route}: {sent}");
    }
}

#[tokio::test]
async fn deepseek_gets_the_effort_and_no_thinking_when_it_is_off() {
    for (route, effort, off) in [
        (
            "chat",
            json!({"reasoning_effort":"high"}),
            json!({"reasoning_effort":"none"}),
        ),
        (
            "responses",
            json!({"reasoning":{"effort":"high"}}),
            json!({"reasoning":{"effort":"none"}}),
        ),
        (
            "anthropic",
            json!({"output_config":{"effort":"high"}}),
            json!({"thinking":{"type":"disabled"}}),
        ),
    ] {
        for (settings, disabled) in [(effort, false), (off, true)] {
            let mut body = history(route);
            body.as_object_mut()
                .unwrap()
                .extend(settings.as_object().unwrap().clone());
            let sent = foreign_with(route, body, "deepseek-flash", configured).await;
            assert_eq!(sent["thinking"]["type"] == "disabled", disabled, "{route}: {sent}");
            assert_eq!(outline(&sent)[1].contains("thinking"), !disabled, "{route}: {sent}");
            if !disabled {
                assert_eq!(sent["output_config"]["effort"], "high", "{route}: {sent}");
            }
        }
    }
}

#[tokio::test]
async fn other_models_get_joined_turns_only_and_claude_models_the_turns_as_sent() {
    let sent = foreign_model("anthropic", history("anthropic"), "glm-5").await;
    assert_eq!(
        outline(&sent)[1],
        "assistant: redacted_thinking text tool_use tool_use",
        "{sent}"
    );
    let sent = foreign_model("anthropic", history("anthropic"), "claude-sonnet-5-5").await;
    assert_eq!(sent["messages"].as_array().unwrap().len(), 5, "{sent}");
}
