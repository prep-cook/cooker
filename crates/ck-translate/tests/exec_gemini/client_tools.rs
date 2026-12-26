//! Codex CLI's namespace and custom tools, in the shape it sends them, over the Gemini API.
use super::*;

fn codex_request(stream: bool) -> Value {
    let text = |text: &str| json!([{"type": "input_text", "text": text}]);
    json!({
        "model": "client-model",
        "instructions": "You are a coding agent.",
        "input": [
            {"type": "message", "id": "msg_1", "role": "developer", "content": text("<permissions instructions>")},
            {"type": "message", "id": "msg_2", "role": "user", "content": text("say hi")}
        ],
        "tools": [
            {"type": "function", "name": "exec_command", "description": "Runs a command.", "strict": false,
             "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}},
            {"type": "namespace", "name": "multi_agent_v1", "description": "Sub-agents.", "tools": [
                {"type": "function", "name": "close_agent", "description": "Close an agent.", "strict": false,
                 "parameters": {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}}
            ]},
            {"type": "custom", "name": "apply_patch", "description": "Edits files.",
             "format": {"type": "grammar", "syntax": "lark", "definition": "start: patch"}},
            {"type": "web_search", "external_web_access": false}
        ],
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "store": false,
        "stream": stream,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": "key-1",
        "client_metadata": {"session_id": "session-1"}
    })
}

/// A plain call, a namespace's and a custom tool's, the last without Gemini's optional id.
fn answer() -> String {
    json!({
        "candidates": [{"index": 0, "finishReason": "STOP", "content": {"role": "model", "parts": [
            {"functionCall": {"id": "call_a", "name": "exec_command", "args": {"cmd": "ls"}}},
            {"functionCall": {"id": "call_b", "name": "multi_agent_v1__close_agent", "args": {"target": "a1"}}},
            {"functionCall": {"name": "apply_patch", "args": {"input": "*** Begin Patch\n\"é\"\n*** End Patch"}}}
        ]}}],
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5},
        "modelVersion": MODEL,
        "responseId": "r1"
    })
    .to_string()
}

/// Sends `body` to a Gemini upstream that answers with `reply`: the upload, and what the
/// Responses client gets back.
async fn turn(body: &Value, reply: Reply) -> (Value, String) {
    let streams = Streams::new();
    let upstream = StreamUpstream::start([reply]).await;
    let bytes = body.to_string();
    let run = run(&streams, &upstream, Client::Responses, Operation::Generate, &bytes, 64).await;
    let (outcome, _, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let mode = if body["stream"] == true {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let mut egress = crate::support::responses_egress(&mut owner, Operation::Generate, mode).unwrap();
    let out = deliver(&streams, &mut owner, &mut egress);
    (json_body(&upstream.captured()[0]), out)
}

/// The calls of a response, without the item ids the egress generates.
fn calls(output: &Value) -> Vec<Value> {
    let mut items = output.as_array().unwrap().clone();
    items.retain(|item| item.get("call_id").is_some());
    for item in &mut items {
        item.as_object_mut().unwrap().remove("id");
    }
    items
}

fn assert_client_calls(items: &[Value]) {
    let patch_id = &items[2]["call_id"];
    assert!(patch_id.as_str().is_some_and(|id| !id.is_empty()), "{items:?}");
    let want = [
        json!({"type": "function_call", "status": "completed", "call_id": "call_a", "name": "exec_command",
               "arguments": "{\"cmd\":\"ls\"}"}),
        json!({"type": "function_call", "status": "completed", "call_id": "call_b", "name": "close_agent",
               "namespace": "multi_agent_v1", "arguments": "{\"target\":\"a1\"}"}),
        json!({"type": "custom_tool_call", "status": "completed", "call_id": patch_id, "name": "apply_patch",
               "input": "*** Begin Patch\n\"é\"\n*** End Patch"}),
    ];
    assert_eq!(items, want);
}

#[tokio::test]
async fn codex_runs_a_tool_loop_over_gemini() {
    let mut body = codex_request(true);
    let (mut sent, out) = turn(&body, Reply::sse(format!("data: {}\r\n\r\n", answer()))).await;
    let events: Vec<Value> = out
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect();
    let completed = events.iter().find(|e| e["type"] == "response.completed").unwrap();
    let items = calls(&completed["response"]["output"]);
    assert_client_calls(&items);
    let input: String = events
        .iter()
        .filter(|e| e["type"] == "response.custom_tool_call_input.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    assert_eq!(input, "*** Begin Patch\n\"é\"\n*** End Patch");
    assert!(!out.contains("multi_agent_v1__close_agent"), "{out}");

    let patch = &mut sent["tools"][0]["functionDeclarations"][2];
    let description = patch["description"].take();
    assert!(description.as_str().unwrap().contains("start: patch"), "{description}");
    let schema = patch["parametersJsonSchema"].take();
    assert_eq!(schema["required"], json!(["input"]));
    assert_eq!(schema["properties"]["input"]["type"], "string");
    let first = json!({
        "contents": [{"role": "user", "parts": [{"text": "say hi"}]}],
        "systemInstruction": {"parts": [{"text": "You are a coding agent."}, {"text": "<permissions instructions>"}]},
        "tools": [{"functionDeclarations": [
            {"name": "exec_command", "description": "Runs a command.", "parametersJsonSchema":
             {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}},
            {"name": "multi_agent_v1__close_agent", "description": "Close an agent.", "parametersJsonSchema":
             {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}},
            {"name": "apply_patch", "description": null, "parametersJsonSchema": null}
        ]}],
        "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}}
    });
    assert_eq!(sent, first, "{sent:#}");

    // The second turn sends the calls back, and their results in another order.
    let patch_id = items[2]["call_id"].clone();
    let input = body["input"].as_array_mut().unwrap();
    input.extend(items);
    input.push(json!({"type": "custom_tool_call_output", "call_id": patch_id, "output": "patched"}));
    input.push(json!({"type": "function_call_output", "call_id": "call_b", "output": "closed"}));
    input.push(json!({"type": "function_call_output", "call_id": "call_a", "output": "a.txt"}));
    let (sent, _) = turn(&body, Reply::sse(SSE)).await;
    let call = |id: &Value, name: &str, args: Value| json!({"functionCall": {"name": name, "id": id, "args": args}});
    let result = |id: &Value, name: &str, text: &str| json!({"functionResponse": {"name": name, "id": id, "response": {"result": text}}});
    let (a, b) = (json!("call_a"), json!("call_b"));
    let mut first_call = call(&a, "exec_command", json!({"cmd": "ls"}));
    first_call["thoughtSignature"] = "skip_thought_signature_validator".into();
    let history = json!([
        {"role": "user", "parts": [{"text": "say hi"}]},
        {"role": "model", "parts": [
            first_call,
            call(&b, "multi_agent_v1__close_agent", json!({"target": "a1"})),
            call(&patch_id, "apply_patch", json!({"input": "*** Begin Patch\n\"é\"\n*** End Patch"}))
        ]},
        {"role": "user", "parts": [
            result(&a, "exec_command", "a.txt"),
            result(&b, "multi_agent_v1__close_agent", "closed"),
            result(&patch_id, "apply_patch", "patched")
        ]}
    ]);
    assert_eq!(sent["contents"], history, "{sent:#}");
}

#[tokio::test]
async fn a_buffered_answer_gives_the_clients_calls_back() {
    let (_, out) = turn(&codex_request(false), Reply::json(answer())).await;
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_client_calls(&calls(&out["output"]));
}
