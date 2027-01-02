use super::*;

#[test]
fn gemini_search_interactions_clients() {
    let mut responses = json!({"model":"m","input":"hi","tools":[{"type":"web_search"}]});
    let chat = json!({"model":"m","messages":[{"role":"user","content":"hi"}],"web_search_options":{}});
    let messages = json!({"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"web_search_20250305","name":"web_search"}]});
    for (client, request) in [("responses", &responses), ("openai", &chat), ("claude", &messages)] {
        assert_eq!(
            sent(client, request).unwrap()["tools"],
            json!([{"type":"google_search"}])
        );
    }
    responses["tool_choice"] = json!("none");
    assert!(sent("responses", &responses).unwrap().get("tools").is_none());
    responses["tool_choice"] = json!("auto");
    responses["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"function","name":"f","parameters":{"type":"object"}}));
    assert_eq!(
        sent("responses", &responses).unwrap()["tools"],
        json!([responses["tools"][1]])
    );
}
