use super::*;

const HAIKU: &str = "claude-haiku-5-5";

fn search() -> Value {
    json!({"type":"web_search_20250305","name":"web_search","cache_control":{"type":"ephemeral"}})
}

fn opt_in(exchange: &mut Exchange) {
    exchange
        .credential
        .attributes
        .insert("native_tool_search".into(), "true".into());
}

async fn sent_tools(route: &str, body: Value) -> Value {
    let sent = foreign_with(route, body, HAIKU, opt_in).await;
    assert!(sent.get("web_search_options").is_none());
    sent
}

#[tokio::test]
async fn responses_search_variants_and_forced_choices() {
    for kind in [
        "web_search",
        "web_search_2025_08_26",
        "web_search_preview",
        "web_search_preview_2025_03_11",
    ] {
        let tool = json!({"type":kind});
        let mut body = json!({"model":"alias","max_output_tokens":1024,"input":"hi","tools":[tool]});
        let sent = sent_tools("responses", body.clone()).await;
        assert_eq!(sent["tools"], json!([search()]));
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"function","name":"read","parameters":{"type":"object"}}));
        body["tool_choice"] = tool;
        let sent = sent_tools("responses", body).await;
        assert_eq!(sent["tool_choice"], json!({"type":"tool","name":"web_search"}));
        assert_eq!(sent["tools"][0]["name"], "read");
        assert_eq!(sent["tools"][1], search());
    }
}

#[tokio::test]
async fn shared_search_options_and_custom_tools() {
    let location = json!({"type":"approximate","country":"FR","region":"IDF","city":"Paris","timezone":"Europe/Paris"});
    let mut body = json!({"model":"alias","max_output_tokens":1024,"input":"hi",
        "tools":[{"type":"custom","name":"notes"},{"type":"web_search","max_uses":2,"user_location":location,
        "filters":{"allowed_domains":["example.test"]},"search_context_size":"high"}],"tool_choice":"required"});
    let sent = sent_tools("responses", body.clone()).await;
    assert_eq!(sent["tools"][0]["name"], "notes");
    assert_eq!(
        sent["tools"][1],
        json!({"type":"web_search_20250305","name":"web_search","max_uses":2,
        "user_location":location,"allowed_domains":["example.test"],"cache_control":{"type":"ephemeral"}})
    );
    assert_eq!(sent["tool_choice"]["type"], "any");
    body["tools"][1]["filters"] = json!({"blocked_domains":["example.test"]});
    body["tool_choice"] = json!({"type":"allowed_tools","mode":"required","tools":[{"type":"web_search"}]});
    let sent = sent_tools("responses", body).await;
    assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
    assert_eq!(sent["tools"][0]["blocked_domains"], json!(["example.test"]));
    assert_eq!(sent["tool_choice"], json!({"type":"tool","name":"web_search"}));
}

#[tokio::test]
async fn chat_and_gemini_search_with_and_without_functions() {
    let mut chat =
        json!({"model":"alias","max_tokens":1024,"messages":[{"role":"user","content":"hi"}],"web_search_options":{}});
    let mut gemini = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}], "generationConfig":{"maxOutputTokens":1024},"tools":[{"googleSearch":{}}]});
    for (route, body) in [("chat", &chat), ("gemini", &gemini)] {
        assert_eq!(sent_tools(route, body.clone()).await["tools"], json!([search()]));
    }
    let function = json!({"name":"read","parameters":{"type":"object"}});
    chat["tools"] = json!([{"type":"function","function":function}]);
    chat["web_search_options"] =
        json!({"search_context_size":"low","user_location":{"type":"approximate","approximate":{"city":"Paris"}}});
    let sent = sent_tools("chat", chat).await;
    assert_eq!(sent["tools"][0]["name"], "read");
    assert_eq!(
        sent["tools"][1]["user_location"],
        json!({"type":"approximate","city":"Paris"})
    );
    gemini["tools"] = json!([{"googleSearch":{"excludeDomains":["example.test"]}},{"functionDeclarations":[function]}]);
    let sent = sent_tools("gemini", gemini).await;
    assert_eq!(sent["tools"][0]["name"], "read");
    assert_eq!(sent["tools"][1]["blocked_domains"], json!(["example.test"]));
}

#[tokio::test]
async fn no_live_search_without_access_or_compatible_model_support() {
    let mut body = json!({"model":"alias","max_output_tokens":1024,"input":"hi","tools":[{"type":"web_search"}]});
    assert!(
        foreign_with("responses", body.clone(), "unknown", opt_in)
            .await
            .get("tools")
            .is_none()
    );
    assert_eq!(sent_tools("responses", body.clone()).await["tools"], json!([search()]));
    body["tools"][0]["external_web_access"] = json!(false);
    assert!(sent_tools("responses", body).await.get("tools").is_none());
}

#[tokio::test]
async fn compatible_search_requires_endpoint_opt_in() {
    let body = json!({"model":"alias","max_output_tokens":1024,"input":"hi","tools":[{"type":"web_search"}],
        "tool_choice":"auto","parallel_tool_calls":true});
    let sent = foreign_model("responses", body.clone(), HAIKU).await;
    assert!(sent.get("tools").is_none());
    assert!(sent.get("tool_choice").is_none());
    let sent = foreign_with("responses", body, HAIKU, |exchange| {
        let base = &exchange.credential.attributes["base_url"];
        let key = &exchange.credential.attributes["api_key"];
        exchange.cfg = ck_config::Config::parse(&format!(
            "api-keys:\n  claude:\n    - name: local\n      base-url: {base}\n      keys:\n        - api-key: {key}\n          native-tool-search: true\n"
        ))
        .unwrap();
    })
    .await;
    assert_eq!(sent["tools"], json!([search()]));
    assert_eq!(
        sent["tool_choice"],
        json!({"type":"auto","disable_parallel_tool_use":false})
    );
}

#[test]
fn compatible_search_checks_the_executor_origin_when_the_key_has_no_base() {
    use ck_provider::types::Execute;
    let mut key = credential("claude", "", "fixture");
    key.attributes.remove("base_url");
    let mut fixture = Fixture::with(key, "https://gateway.example.test", HAIKU);
    let executor = &fixture.executors.claude;
    assert!(!executor.capability(&fixture.exchange.attempt()).web_search);
    opt_in(&mut fixture.exchange);
    assert!(executor.capability(&fixture.exchange.attempt()).web_search);
}

#[tokio::test]
async fn chat_allow_list_only_offers_the_function() {
    let body = json!({"model":"alias","max_tokens":1024,"messages":[{"role":"user","content":"hi"}],
        "web_search_options":{},
        "tools":[{"type":"function","function":{"name":"web_search","parameters":{"type":"object"}}}],
        "tool_choice":{"type":"allowed_tools","allowed_tools":{"mode":"required",
            "tools":[{"type":"function","function":{"name":"web_search"}}]}}});
    let sent = sent_tools("chat", body).await;
    assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
    assert_eq!(sent["tools"][0]["input_schema"], json!({"type":"object"}));
    assert_eq!(sent["tool_choice"], json!({"type":"tool","name":"web_search"}));
}

#[tokio::test]
async fn nullable_search_filters_leave_domains_unrestricted() {
    for filters in [Value::Null, json!({"allowed_domains":null})] {
        let body = json!({"model":"alias","max_output_tokens":1024,"input":"hi",
            "tools":[{"type":"web_search","filters":filters}]});
        assert_eq!(sent_tools("responses", body).await["tools"], json!([search()]));
    }
}
