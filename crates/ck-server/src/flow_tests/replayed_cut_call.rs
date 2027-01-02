use super::*;

const CUT: &str = r#"{"path":"story.txt","content":"Once upon"#;

/// The arguments of the `write_file` call in a provider request.
fn arguments(sent: &Value) -> Option<&Value> {
    match sent {
        Value::Object(members) => {
            let named = members.get("name").is_some_and(|name| name == "write_file");
            ["input", "args", "arguments"]
                .iter()
                .find_map(|key| members.get(*key).filter(|_| named))
                .or_else(|| members.values().find_map(arguments))
        }
        Value::Array(items) => items.iter().find_map(arguments),
        _ => None,
    }
}

#[tokio::test]
async fn a_replayed_cut_call_reaches_every_provider() {
    let chat = json!([
        {"role":"user","content":"Write a story."},
        {"role":"assistant","content":null,"tool_calls":[
            {"id":"call_cut","type":"function","function":{"name":"write_file","arguments":CUT}}]},
        {"role":"tool","tool_call_id":"call_cut","content":"cut off"}]);
    let responses = json!([
        {"role":"user","content":"Write a story."},
        {"type":"function_call","id":"fc_cut","call_id":"call_cut","name":"write_file","arguments":CUT,"status":"incomplete"},
        {"type":"function_call_output","call_id":"call_cut","output":"cut off"}]);
    let empty = json!({});
    let text = json!(CUT);
    let upstream = StreamUpstream::start((0..12).map(|_| Reply::status(400, "application/json", "{}"))).await;
    let entry = |family: &str| {
        format!(
            "  {family}:\n    - {{name: cut, base-url: '{}', keys: [{{api-key: fixture}}], models: [{{name: cut-{family}}}]}}\n",
            upstream.url()
        )
    };
    let families = ["claude", "gemini", "interactions", "xai", "openai-compatibility"];
    let (rt, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n{}",
        families.map(entry).concat()
    ))
    .await;
    crate::install_registry(&rt);
    for (client, field, history) in [
        (Client::Chat, "messages", chat),
        (Client::Responses, "input", responses),
    ] {
        for (family, expected) in families.into_iter().zip([&empty, &empty, &empty, &text, &text]) {
            let model = format!("cut-{family}");
            let before = upstream.requests();
            let (_, answer) = client.post(addr, &model, false, &json!({field: history})).await;
            assert!(upstream.requests() > before, "{client:?} to {family}: {answer}");
            let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
            assert_eq!(
                arguments(&sent),
                Some(expected),
                "{client:?} to {family}: {sent} {answer}"
            );
            assert!(sent.to_string().contains("cut off"), "{sent}");
        }
    }
    server.abort();
}
