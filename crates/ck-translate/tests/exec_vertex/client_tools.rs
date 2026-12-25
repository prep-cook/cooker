//! A Responses client's own tools come back from Vertex as it declared them.
use super::*;

#[tokio::test]
async fn a_responses_client_gets_its_own_tools_back() {
    let part = |name: &str, args: Value| json!({"functionCall": {"name": name, "args": args}});
    let answer = json!({
        "candidates": [{"index": 0, "finishReason": "STOP", "content": {"role": "model", "parts": [
            part("n__f", json!({"x": 1})),
            part("notes", json!({"input": "one"}))
        ]}}],
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}
    });
    let body = json!({"model": "m", "input": "hi", "tools": [
        {"type": "namespace", "name": "n", "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]},
        {"type": "custom", "name": "notes"}
    ]});
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::json(answer.to_string())]).await;
    let run = run(
        &streams,
        &upstream,
        Client::Responses,
        Operation::Generate,
        &body.to_string(),
        64,
    )
    .await;
    let (outcome, _, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let mut egress = crate::support::responses_egress(&mut owner, Operation::Generate, BodyMode::Buffered).unwrap();
    let out: Value = serde_json::from_str(&deliver(&streams, &mut owner, &mut egress)).unwrap();
    let calls: Vec<&Value> = out["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item.get("call_id").is_some())
        .collect();
    assert_eq!((&calls[0]["namespace"], &calls[0]["name"]), (&json!("n"), &json!("f")));
    assert_eq!(
        (&calls[1]["type"], &calls[1]["input"]),
        (&json!("custom_tool_call"), &json!("one"))
    );
}
