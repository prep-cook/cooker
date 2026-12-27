use serde_json::{Value, json};

use super::*;

/// Both rewrites of `request`, without what runs around them.
fn rewritten(request: &Value) -> Value {
    let mut patches = apply_patch::State::new(Format::OpenAIResponse, b"{}", b"{}");
    let cfg = Config::parse("").unwrap();
    let (body, tools) = shape_tools(serde_json::to_vec(request).unwrap(), &cfg, &mut patches).unwrap();
    serde_json::from_slice(&shape_input(body, &tools)).unwrap()
}

fn namespace(name: &str, children: usize) -> Value {
    let tools: Vec<Value> = (0..children)
        .map(|i| json!({"type": "function", "name": format!("f{i}")}))
        .collect();
    json!({"type": "namespace", "name": name, "tools": tools})
}

#[test]
fn a_long_namespace_over_many_tools_is_refused() {
    let request = json!({"model": "grok-4", "input": [], "tools": [namespace(&"n".repeat(1 << 20), 10_000)]});
    let body = serde_json::to_vec(&request).unwrap();
    let headers = http::HeaderMap::new();
    let inbound = Inbound {
        source: Format::OpenAIResponse,
        payload_format: Format::OpenAIResponse,
        model: "grok-4",
        payload: &body,
        original: &body,
        headers: &headers,
        resolved: None,
        execution_session: None,
        derived_session: None,
        principal: "",
        credential: None,
        downstream_websocket: false,
    };
    let cfg = Config::parse("").unwrap();
    let shaped = crate::xai_shape::shape(&inbound, &cfg, None, false, Format::Codex, body.clone(), &body);
    let refused = shaped.err().expect("refused");
    assert_eq!(refused.status, 400);
    assert!(String::from_utf8_lossy(&refused.body).contains("namespace names"));
}

#[test]
fn repeated_namespace_bytes_count_every_list_of_tools() {
    let name = "n".repeat(1024);
    let request = |first: usize, second: usize| {
        let request = json!({
            "tools": [namespace(&name, first)],
            "input": [{"type": "additional_tools", "tools": [namespace(&name, second)]}],
        });
        check_namespace_bytes(&serde_json::to_vec(&request).unwrap())
    };
    assert!(request(512, 512).is_ok());
    assert_eq!(request(512, 513).unwrap_err().status, 400);
}

#[test]
fn a_padded_namespace_type_is_counted_too() {
    let mut tool = namespace(&"n".repeat(1024), 1025);
    tool["type"] = json!(" namespace\n");
    let body = serde_json::to_vec(&json!({"tools": [tool]})).unwrap();
    assert_eq!(check_namespace_bytes(&body).unwrap_err().status, 400);
}

#[test]
fn many_namespaced_calls_and_choices_take_the_name_sent() {
    let call = json!({"type": "function_call", "namespace": "ns", "name": "f0", "call_id": "c", "arguments": "{}"});
    let choice = json!({"type": "function", "namespace": "ns", "name": "f0"});
    let out = rewritten(&json!({
        "model": "grok-4",
        "tools": [namespace("ns", 1)],
        "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": vec![choice; 20_000]},
        "input": vec![call; 20_000],
    }));
    for list in [&out["input"], &out["tool_choice"]["tools"]] {
        let list = list.as_array().unwrap();
        assert_eq!(list.len(), 20_000);
        assert!(
            list.iter()
                .all(|c| c["name"] == "ns__f0" && c.get("namespace").is_none())
        );
    }
}

#[test]
fn a_web_search_alias_skips_every_name_in_use() {
    let call = |name: String| json!({"type": "function_call", "name": name, "call_id": "c"});
    let mut input = vec![call("clientfn_web_search".into())];
    input.extend((1..30_000).map(|i| call(format!("clientfn_web_search_{i}"))));
    input.extend((0..30_000).map(|_| call("web_search".into())));
    let choices = vec![json!({"type": "function", "name": "web_search"}); 20_000];
    let out = rewritten(&json!({
        "model": "grok-4",
        "tools": [{"type": "function", "name": "web_search"}],
        "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": choices},
        "input": input,
    }));
    let alias = "clientfn_web_search_30000";
    assert_eq!(out["tools"][0]["name"], alias);
    assert!(
        out["input"].as_array().unwrap()[30_000..]
            .iter()
            .all(|c| c["name"] == alias)
    );
    assert!(
        out["tool_choice"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] == alias)
    );
}

#[test]
fn many_additional_tools_items_and_union_branches_are_rewritten() {
    let mut input = vec![json!({"type": "additional_tools", "tools": [{"type": "tool_search"}]}); 30_000];
    input.push(json!({"type": "message", "role": "user", "content": "hi"}));
    let branches = vec![json!({"properties": {}}); 50_000];
    let out = rewritten(&json!({
        "model": "grok-4",
        "tools": [{"type": "function", "name": "f", "parameters": {"type": "object", "anyOf": branches}}],
        "input": input,
    }));
    assert_eq!(out["input"].as_array().unwrap().len(), 1);
    let branches = out["tools"][0]["parameters"]["anyOf"].as_array().unwrap();
    assert_eq!(branches.len(), 50_000);
    assert!(branches.iter().all(|b| b["type"] == "object"));
}
