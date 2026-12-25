use super::*;

const RESPONSES_TOOLS: &str = r#"{"model":"gemini-3-pro-preview","input":"hi","tools":[{"type":"namespace","name":"editing","tools":[{"type":"custom","name":"apply_patch","format":{"type":"grammar","definition":"start: patch"}},{"type":"function","name":"inspect","parameters":{"type":"object"}}]},{"type":"namespace","name":"collision","tools":[{"type":"custom","name":"inspect"}]},{"type":"function","name":"collision__inspect","parameters":{"type":"object"}}]}"#;

async fn responses_tools(reply: Reply, request: Value) -> (Value, Result<String, String>) {
    let stream = request["stream"] == true;
    let upstream = StreamUpstream::start([reply]).await;
    let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/responses");
    let output = exchange_run(
        &exchange,
        "responses",
        Operation::Generate,
        stream,
        &serde_json::to_vec(&request).unwrap(),
    )
    .await;
    (upload(&upstream.captured()), output)
}

#[tokio::test]
async fn responses_tool_winners_keep_the_client_namespaces_and_usage() {
    let mut request: Value = serde_json::from_str(RESPONSES_TOOLS).unwrap();
    request["input"] = json!([
        {"type":"additional_tools","tools":[{"type":"function","name":"available","parameters":{"type":"object"}},{"type":"function","name":"editing__apply_patch"}]},
        {"type":"custom_tool_call","call_id":"history-id","namespace":"editing","name":"apply_patch","input":"old patch"},
        {"type":"custom_tool_call_output","call_id":"history-id","output":"done"},
        {"role":"user","content":"hi"}
    ]);
    let body = r#"{"id":"int_1","model":"gemini-3-pro-preview","status":"completed","steps":[{"type":"function_call","id":"patch_1","name":"editing__apply_patch","arguments":{"input":"*** Begin Patch\n*** End Patch"}},{"type":"function_call","id":"inspect_1","name":"editing__inspect","arguments":{"target":1}},{"type":"function_call","id":"plain_1","name":"collision__inspect","arguments":{}}],"usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}}"#;
    let (upload, output) = responses_tools(Reply::json(body), request).await;
    assert_eq!(upload["tools"][0]["name"], "editing__apply_patch");
    assert!(
        upload["tools"][0]["description"]
            .as_str()
            .unwrap()
            .contains("start: patch")
    );
    assert_eq!(upload["tools"][0]["parameters"]["additionalProperties"], false);
    assert_eq!(upload["tools"][1]["name"], "editing__inspect");
    assert_eq!(
        upload["tools"][2],
        json!({"type":"function","name":"collision__inspect","parameters":{"type":"object"}})
    );
    assert_eq!(upload["tools"][3]["name"], "available");
    assert_eq!(upload["tools"].as_array().unwrap().len(), 4);
    let steps = upload["input"].as_array().unwrap();
    assert!(steps.iter().any(|s| s == &json!({"type":"function_call","name":"editing__apply_patch","arguments":{"input":"old patch"},"id":"history-id"})), "{steps:?}");
    assert!(steps.iter().any(|s| s["type"] == "function_result"
        && s["name"] == "editing__apply_patch"
        && s["call_id"] == "history-id"));
    let output: Value = serde_json::from_str(&output.unwrap()).unwrap();
    let items = output["output"].as_array().unwrap();
    let patch = items.iter().find(|i| i["call_id"] == "patch_1").unwrap();
    assert_eq!(patch["type"], "custom_tool_call");
    assert_eq!(patch["namespace"], "editing");
    assert_eq!(patch["name"], "apply_patch");
    assert_eq!(patch["input"], "*** Begin Patch\n*** End Patch");
    let inspect = items.iter().find(|i| i["call_id"] == "inspect_1").unwrap();
    assert_eq!(inspect["type"], "function_call");
    assert_eq!(inspect["namespace"], "editing");
    assert_eq!(inspect["name"], "inspect");
    let winner = items.iter().find(|i| i["call_id"] == "plain_1").unwrap();
    assert_eq!(winner["type"], "function_call");
    assert_eq!(winner["name"], "collision__inspect");
    assert!(winner.get("namespace").is_none());
    assert_eq!(output["usage"]["total_tokens"], 5);
}

fn patch_sse(fragments: &[&str], snapshot: Option<&str>) -> String {
    let mut events = vec![
        json!({"event_type":"step.start","index":0,"step":{"type":"function_call","id":"patch_1","name":"editing__apply_patch"}}),
    ];
    for fragment in fragments {
        events
            .push(json!({"event_type":"step.delta","index":0,"delta":{"type":"arguments_delta","arguments":fragment}}));
    }
    let mut stop = json!({"event_type":"step.stop","index":0});
    if let Some(snapshot) = snapshot {
        stop["step"] = json!({"arguments":snapshot});
    }
    events.push(stop);
    events.push(json!({"event_type":"interaction.completed","interaction":{"id":"int_1","status":"completed","usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}}}));
    events.into_iter().map(|event| format!("data: {event}\n\n")).collect()
}

#[tokio::test]
async fn responses_apply_patch_decodes_split_input_and_checks_its_final_snapshot() {
    let mut request: Value = serde_json::from_str(RESPONSES_TOOLS).unwrap();
    request["stream"] = true.into();
    let parts = [r#"{"in"#, r#"put":"a\uD8"#, r#"3D\uDE"#, r#"00\nb"}"#];
    let (_, output) = responses_tools(
        Reply::sse(patch_sse(&parts, Some(r#"{"input":"a😀\nb"}"#))),
        request.clone(),
    )
    .await;
    let output = output.unwrap();
    let events: Vec<Value> = output
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|v| serde_json::from_str(v).ok())
        .collect();
    let decoded: String = events
        .iter()
        .filter(|e| e["type"] == "response.custom_tool_call_input.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    assert_eq!(decoded, "a😀\nb");
    let done = events
        .iter()
        .find(|e| e["type"] == "response.custom_tool_call_input.done")
        .unwrap();
    assert_eq!(done["input"], decoded);
    let completed = events.iter().find(|e| e["type"] == "response.completed").unwrap();
    assert_eq!(completed["response"]["usage"]["total_tokens"], 5);
    let late = patch_sse(&parts, Some(r#"{"input":"a😀\nb"}"#))
        .replace(r#","name":"editing__apply_patch""#, "")
        .replace(
            r#""step":{"arguments":"#,
            r#""step":{"name":"editing__apply_patch","arguments":"#,
        );
    let (_, output) = responses_tools(Reply::sse(late.clone()), request.clone()).await;
    let output = output.unwrap();
    assert!(output.contains(r#""call_id":"patch_1""#));
    assert!(output.contains("response.custom_tool_call_input.done"));
    assert!(output.contains(r#""total_tokens":5"#));
    let conflicting = late.replace(
        r#""step":{"name":"editing__apply_patch""#,
        r#""step":{"name":"editing__apply_patch","call_id":"conflict""#,
    );
    let (_, output) = responses_tools(Reply::sse(conflicting), request.clone()).await;
    assert!(output.unwrap_err().contains("502"));

    let conflicting = patch_sse(&parts, Some(r#"{"input":"a😀\nb"}"#)).replace(
        r#""step":{"arguments":"#,
        r#""step":{"name":"editing__inspect","arguments":"#,
    );
    let (_, output) = responses_tools(Reply::sse(conflicting), request.clone()).await;
    assert!(output.unwrap_err().contains("502"));
    for (parts, snapshot) in [
        (&[r#"{"input":"a"#][..], None),
        (&[r#"{"input":"a"}"#][..], Some(r#"{"input":"wrong"}"#)),
        (&[r#"{"input":"a","extra":0}"#][..], None),
    ] {
        let (_, output) = responses_tools(Reply::sse(patch_sse(parts, snapshot)), request.clone()).await;
        assert!(output.unwrap_err().contains("502"));
    }
}
