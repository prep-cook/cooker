use super::*;

#[tokio::test]
async fn only_advisor_loses_nested_suffix() {
    let body = json!({"model": SONNET, "max_tokens": 64,
        "tools": [{"type":"advisor_1","model":"nested(high)"},
            {"type":"custom","name":"lookup","input_schema":{"type":"object"},"model":"other(high)"}],
        "messages": [{"role":"user","content":"x"}]});
    for count in [false, true] {
        let sent = new_wire(&always(), SONNET, &[], &body, count).await;
        let sent: Value = serde_json::from_str(&sent.body).unwrap();
        assert!(sent["tools"][0]["model"] == "nested");
        assert!(sent["tools"][1]["model"] == "other(high)");
    }
}

#[tokio::test]
async fn confirmed_main_turn_preserves_client_bytes() {
    let key = credential("claude", ORIGIN, "local");
    let (fixture, recorder) = at(ORIGIN, &key, HAIKU, &main_turn());
    let mut body = title_body();
    body["stream"] = json!(true);
    body["messages"][0]["content"] = json!([
        {"type":"text","text":""}, {"type":"text","text":"x"},
        {"type":"text","text":" ","cache_control":{"type":"ephemeral"}}
    ]);
    let bytes = serde_json::to_string_pretty(&body).unwrap();
    let (started, _, _request) = fixture.anthropic(bytes.as_bytes(), Operation::Generate).await;
    assert!(started.is_err());
    let sent = recorder.0.lock().unwrap().pop().unwrap();
    assert!(sent.body == bytes);
}
