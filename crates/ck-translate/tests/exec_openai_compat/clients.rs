//! What real clients send, shortened, through the relay to a Chat upstream.
use super::*;

const CODEX: &str = r##"{
  "model": "client-model",
  "instructions": "You are a coding agent.",
  "input": [
    {"type": "message", "id": "msg_1", "role": "developer", "content": [
      {"type": "input_text", "text": "<skills_instructions>"},
      {"type": "input_text", "text": "<permissions instructions>"}
    ]},
    {"type": "message", "id": "msg_2", "role": "user", "content": [{"type": "input_text", "text": "say hi"}]}
  ],
  "tools": [
    {"type": "function", "name": "exec_command", "description": "Runs a command.", "strict": false,
     "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}},
    {"type": "namespace", "name": "multi_agent_v1", "description": "Sub-agents.", "tools": [
      {"type": "function", "name": "close_agent", "description": "Close an agent.", "strict": false,
       "parameters": {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}}
    ]},
    {"type": "custom", "name": "notes", "description": "Takes a note.", "format": {"type": "text"}},
    {"type": "web_search", "external_web_access": false}
  ],
  "tool_choice": "auto",
  "parallel_tool_calls": true,
  "reasoning": {"effort": "medium", "summary": "auto"},
  "text": {"verbosity": "low"},
  "store": false,
  "stream": true,
  "include": ["reasoning.encrypted_content"],
  "prompt_cache_key": "key-1",
  "client_metadata": {"session_id": "session-1"}
}"##;

const CLAUDE_CODE: &str = r#"{
  "model": "client-model",
  "system": [
    {"type": "text", "text": "You are an agent."},
    {"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral"}}
  ],
  "messages": [
    {"role": "user", "content": [{"type": "text", "text": "<system-reminder>"}, {"type": "text", "text": "say hi"}]},
    {"role": "assistant", "content": [
      {"type": "thinking", "thinking": "think", "signature": ""},
      {"type": "tool_use", "id": "call_1", "name": "Agent", "input": {"prompt": "x"}}
    ]},
    {"role": "user", "content": [
      {"type": "tool_result", "tool_use_id": "call_1", "content": "no such agent", "is_error": true,
       "cache_control": {"type": "ephemeral"}}
    ]}
  ],
  "tools": [
    {"name": "Agent", "description": "Launches an agent.",
     "input_schema": {"type": "object", "properties": {"prompt": {"type": "string"}}, "required": ["prompt"]}},
    {"type": "web_search_20250305", "name": "web_search", "max_uses": 8}
  ],
  "metadata": {"user_id": "user-1"},
  "max_tokens": 32000,
  "thinking": {"type": "adaptive", "display": "omitted"},
  "context_management": {"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]},
  "output_config": {"effort": "high"},
  "stream": true
}"#;

fn no_responses() -> Reply {
    Reply::status(404, "application/json", r#"{"error":{"message":"no route"}}"#)
}

/// Sends `body` to a Chat upstream that answers with `answer`: the Chat upload, and what the
/// client gets back.
async fn turn(protocol: &str, body: &Value, answer: Reply) -> (Value, String) {
    let replies = if protocol == "responses" {
        vec![no_responses(), answer]
    } else {
        vec![answer]
    };
    let upstream = StreamUpstream::start(replies).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let bytes = body.to_string();
    let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, bytes.as_bytes(), 64).await;
    let (outcome, _, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    let calls = upstream.captured();
    let sent = calls.last().unwrap();
    assert_eq!(sent.path, "/v1/chat/completions");
    let mode = if body["stream"] == true {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let egress = crate::support::responses_egress(&mut stream, Operation::Generate, mode).unwrap();
    let out = deliver(egress, &mut stream, streams.reader(id)).await;
    (json_body(sent), out)
}

/// Two parallel calls: one in a namespace, one of a custom tool, its input split mid-escape.
fn calls_sse() -> Reply {
    let call = |index: u8, id: &str, name: &str| {
        format!(
            r#"{{"tool_calls":[{{"index":{index},"id":"{id}","type":"function","function":{{"name":"{name}","arguments":""}}}}]}}"#
        )
    };
    let arguments =
        |index: u8, text: &str| json!({"tool_calls": [{"index": index, "function": {"arguments": text}}]}).to_string();
    Reply::sse(
        [
            chunk(&call(0, "call_a", "multi_agent_v1__close_agent"), "null"),
            chunk(&arguments(0, r#"{"target":"#), "null"),
            chunk(&arguments(0, r#""a1"}"#), "null"),
            chunk(&call(1, "call_b", "notes"), "null"),
            chunk(&arguments(1, r#"{"input":"one\"#), "null"),
            chunk(&arguments(1, r#"ntwo"}"#), "null"),
            chunk("{}", r#""tool_calls""#),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat(),
    )
}

fn completed(out: &str) -> Value {
    out.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "response.completed")
        .unwrap_or_else(|| panic!("no completed event: {out}"))["response"]
        .clone()
}

/// The calls of a response without the ids the egress generates.
fn calls(output: &Value) -> Vec<Value> {
    let mut items: Vec<Value> = output
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item.get("call_id").is_some())
        .cloned()
        .collect();
    for item in &mut items {
        item.as_object_mut().unwrap().remove("id");
    }
    items
}

#[tokio::test]
async fn codex_runs_a_tool_loop_over_chat() {
    let mut body: Value = serde_json::from_str(CODEX).unwrap();
    let (sent, out) = turn("responses", &body, calls_sse()).await;
    let first = json!({
        "model": "up-model",
        "messages": [
            {"role": "system", "content": [
                {"type": "text", "text": "You are a coding agent."},
                {"type": "text", "text": "<skills_instructions>"},
                {"type": "text", "text": "<permissions instructions>"}
            ]},
            {"role": "user", "content": [{"type": "text", "text": "say hi"}]}
        ],
        "tools": [
            {"type": "function", "function": {"name": "exec_command", "description": "Runs a command.", "strict": false,
             "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}}},
            {"type": "function", "function": {"name": "multi_agent_v1__close_agent", "description": "Close an agent.", "strict": false,
             "parameters": {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}}},
            {"type": "function", "function": {"name": "notes", "description": "Takes a note.",
             "parameters": {"type": "object", "properties": {"input": {"type": "string"}}, "required": ["input"]}}}
        ],
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "reasoning_effort": "medium",
        "prompt_cache_key": "key-1",
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    assert_eq!(sent, first, "{sent:#}");
    let want = [
        json!({"type": "function_call", "status": "completed", "call_id": "call_a", "name": "close_agent",
               "namespace": "multi_agent_v1", "arguments": "{\"target\":\"a1\"}"}),
        json!({"type": "custom_tool_call", "status": "completed", "call_id": "call_b", "name": "notes", "input": "one\ntwo"}),
    ];
    let items = calls(&completed(&out)["output"]);
    assert_eq!(items, want, "{out}");
    assert!(out.contains("response.custom_tool_call_input.done"), "{out}");
    assert!(!out.contains("multi_agent_v1__close_agent"), "{out}");

    // The second turn sends the calls and their results back.
    let input = body["input"].as_array_mut().unwrap();
    input.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "later"}]}));
    input.push(json!({"type": "reasoning", "summary": [], "encrypted_content": "foreign"}));
    input.push(json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "plan"}]}));
    input.extend(items);
    input.push(json!({"type": "function_call_output", "call_id": "call_a", "output": "closed"}));
    input.push(json!({"type": "custom_tool_call_output", "call_id": "call_b", "output": "noted"}));
    let (sent, _) = turn("responses", &body, Reply::sse(sse())).await;
    let history = json!([
        {"role": "system", "content": [{"type": "text", "text": "later"}]},
        {"role": "assistant", "reasoning_content": "plan", "tool_calls": [
            {"id": "call_a", "type": "function",
             "function": {"name": "multi_agent_v1__close_agent", "arguments": "{\"target\":\"a1\"}"}},
            {"id": "call_b", "type": "function",
             "function": {"name": "notes", "arguments": "{\"input\":\"one\\ntwo\"}"}}
        ]},
        {"role": "tool", "tool_call_id": "call_a", "content": "closed"},
        {"role": "tool", "tool_call_id": "call_b", "content": "noted"}
    ]);
    let mut second = first;
    let messages = second["messages"].as_array_mut().unwrap();
    messages.extend(history.as_array().unwrap().iter().cloned());
    assert_eq!(sent, second, "{sent:#}");
}

/// Some clients list a namespace's tools as `children`.
#[tokio::test]
async fn a_namespace_may_list_its_tools_as_children() {
    let body: Value = serde_json::from_str(CODEX).unwrap();
    let children: Value =
        serde_json::from_str(&CODEX.replace(r#""Sub-agents.", "tools""#, r#""Sub-agents.", "children""#)).unwrap();
    assert_ne!(body, children);
    let (want, _) = turn("responses", &body, Reply::sse(sse())).await;
    let (sent, _) = turn("responses", &children, Reply::sse(sse())).await;
    assert_eq!(sent, want, "{sent:#}");
}

/// A buffered answer names the client's tools too.
#[tokio::test]
async fn a_buffered_answer_gives_the_clients_calls_back() {
    let mut body: Value = serde_json::from_str(CODEX).unwrap();
    body["stream"] = json!(false);
    let answer = json!({"id": "c1", "object": "chat.completion", "created": 1, "model": "up-model", "choices": [
        {"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_a", "type": "function", "function": {"name": "multi_agent_v1__close_agent", "arguments": "{}"}},
            {"id": "call_b", "type": "function", "function": {"name": "notes", "arguments": "{\"input\":\"x\"}"}}
        ]}}
    ]});
    let (_, out) = turn(
        "responses",
        &body,
        Reply::status(200, "application/json", answer.to_string()),
    )
    .await;
    let out: Value = serde_json::from_str(&out).unwrap();
    let items = calls(&out["output"]);
    assert_eq!(items[0]["name"], "close_agent", "{out}");
    assert_eq!(items[0]["namespace"], "multi_agent_v1", "{out}");
    assert_eq!(items[1]["type"], "custom_tool_call", "{out}");
    assert_eq!(items[1]["input"], "x", "{out}");
}

#[tokio::test]
async fn claude_code_reaches_a_chat_upstream() {
    let body: Value = serde_json::from_str(CLAUDE_CODE).unwrap();
    let (sent, _) = turn("anthropic", &body, Reply::sse(sse())).await;
    let want = json!({
        "model": "up-model",
        "messages": [
            {"role": "system", "content": [
                {"type": "text", "text": "You are an agent."},
                {"type": "text", "text": "Be brief."}
            ]},
            {"role": "user", "content": [
                {"type": "text", "text": "<system-reminder>"},
                {"type": "text", "text": "say hi"}
            ]},
            {"role": "assistant", "content": "", "reasoning_content": "think", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "Agent", "arguments": "{\"prompt\":\"x\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": "Error: no such agent"}
        ],
        "tools": [
            {"type": "function", "function": {"name": "Agent", "description": "Launches an agent.",
             "parameters": {"type": "object", "properties": {"prompt": {"type": "string"}}, "required": ["prompt"]}}}
        ],
        "max_tokens": 32000,
        "reasoning_effort": "high",
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    assert_eq!(sent, want, "{sent:#}");
}

/// A thinking budget and switch become an effort.
#[tokio::test]
async fn thinking_settings_become_an_effort() {
    let hello = json!([{"role": "user", "content": "hi"}]);
    for (thinking, effort) in [
        (json!({"type": "enabled", "budget_tokens": 4000}), json!("medium")),
        (json!({"type": "disabled"}), json!("none")),
        (json!({"type": "adaptive"}), Value::Null),
    ] {
        let body = json!({"model": "m", "max_tokens": 8192, "stream": true, "messages": hello, "thinking": thinking});
        let (sent, _) = turn("anthropic", &body, Reply::sse(sse())).await;
        assert_eq!(sent["reasoning_effort"], effort, "{thinking}: {sent}");
    }
}

/// Forcing a hosted tool the relay lacks is a 400 that names it, and nothing goes to Chat.
#[tokio::test]
async fn a_forced_hosted_tool_is_named_in_the_refusal() {
    for choice in [json!({"type": "web_search"}), json!("required")] {
        let upstream = StreamUpstream::start([no_responses()]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let body = json!({"model": "m", "stream": true, "input": "hi", "tools": [{"type": "web_search"}], "tool_choice": choice});
        let bytes = body.to_string();
        let (started, _, _request) = run(
            &streams,
            &exchange,
            "responses",
            Operation::Generate,
            bytes.as_bytes(),
            64,
        )
        .await;
        let Err(error) = started else {
            panic!("accepted {choice}");
        };
        assert_eq!(error.status, 400);
        let text = String::from_utf8_lossy(&error.body).into_owned();
        assert!(text.contains("web_search"), "{text}");
        assert_eq!(upstream.captured().len(), 1);
    }
}

const GEMINI_CLI: &str = r#"{
  "systemInstruction": {"role": "user", "parts": [{"text": "You are an agent."}]},
  "contents": [
    {"role": "user", "parts": [{"text": "weather?"}]},
    {"role": "model", "parts": [
      {"text": "plan", "thought": true},
      {"functionCall": {"id": "call_1", "name": "weather", "args": {"city": "Taipei"}}, "thoughtSignature": "c2ln"}
    ]},
    {"role": "user", "parts": [
      {"functionResponse": {"id": "call_1", "name": "weather", "response": {"output": "19C", "ok": true}}}
    ]}
  ],
  "tools": [
    {"functionDeclarations": [{"name": "weather", "description": "Weather.",
     "parameters": {"type": "OBJECT", "properties": {"city": {"type": "STRING"}}}}]},
    {"googleSearch": {}}
  ],
  "generationConfig": {"temperature": 1, "topP": 0.95, "topK": 64, "maxOutputTokens": 64, "seed": 7,
    "thinkingConfig": {"includeThoughts": true, "thinkingBudget": 2048}},
  "safetySettings": [{"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_NONE"}]
}"#;

#[tokio::test]
async fn a_gemini_client_reaches_a_chat_upstream() {
    let body: Value = serde_json::from_str(GEMINI_CLI).unwrap();
    let (sent, _) = turn("gemini", &body, Reply::sse(sse())).await;
    let want = json!({
        "model": "up-model",
        "messages": [
            {"role": "system", "content": [{"type": "text", "text": "You are an agent."}]},
            {"role": "user", "content": [{"type": "text", "text": "weather?"}]},
            {"role": "assistant", "content": "", "reasoning_content": "plan", "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "weather", "arguments": "{\"city\":\"Taipei\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": "{\"output\":\"19C\",\"ok\":true}"}
        ],
        "tools": [{"type": "function", "function": {"name": "weather", "description": "Weather.",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}}],
        "temperature": 1,
        "top_p": 0.95,
        "max_tokens": 64,
        "seed": 7,
        "reasoning_effort": "medium",
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    assert_eq!(sent, want, "{sent:#}");
}

/// A Chat client's request goes on as sent, what only its own provider knows included.
#[tokio::test]
async fn a_chat_client_is_passed_on_unchanged() {
    let mut body = json!({
        "model": "client-model",
        "messages": [
            {"role": "developer", "content": "a"},
            {"role": "system", "content": "b"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"},
            {"role": "system", "content": "c"}
        ],
        "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}],
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "reasoning_effort": "high",
        "verbosity": "low",
        "store": true,
        "metadata": {"k": "v"},
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    let (sent, _) = turn("chat", &body, Reply::sse(sse())).await;
    body["model"] = json!("up-model");
    assert_eq!(sent, body, "{sent:#}");
}
