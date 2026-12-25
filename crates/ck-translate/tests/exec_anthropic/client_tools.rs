//! Shortened Codex CLI request, with a custom tool and a name collision.
use super::*;
use ck_provider::codec::RequestEgress;
use ck_provider::codec::anthropic::request::{AnthropicCapability, Egress};

fn codex() -> Value {
    json!({
        "model":"alias", "instructions":"Help with code.",
        "input":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"Be brief."}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"Close the agent."}]}
        ],
        "tools":[
            {"type":"namespace","name":"multi_agent_v1","description":"Agents","tools":[
                {"type":"function","name":"close_agent","description":"Close an agent.","strict":false,
                 "parameters":{"type":"object","properties":{"target":{"type":"string"}},"required":["target"]}}
            ]},
            {"type":"function","name":"multi_agent_v1__close_agent","parameters":{"type":"object"}},
            {"type":"custom","name":"notes","description":"Take a note.","format":{"type":"text"}},
            {"type":"web_search","external_web_access":false}
        ],
        "tool_choice":"auto", "parallel_tool_calls":true, "reasoning":{"effort":"medium","summary":"auto"},
        "store":false, "stream":true, "include":["reasoning.encrypted_content"],
        "prompt_cache_key":"local", "client_metadata":{"session_id":"local"}
    })
}

fn ingress(streams: &Streams, request: &mut Writer) -> responses::request::Ingress {
    responses::request::Ingress::new(
        request,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        LIMIT,
    )
    .unwrap()
}

fn encode(body: &Value) -> codec::Result<Value> {
    let streams = Streams::new();
    let mut request = streams.request();
    let mut ingress = ingress(&streams, &mut request);
    ingress.advance(&mut request, &serde_json::to_vec(body).unwrap())?;
    let capability = AnthropicCapability {
        default_max_tokens: Some(4096),
        ..Default::default()
    };
    let ready = ingress.finish(&mut request, &capability)?;
    let lease = Egress {
        destination: "anthropic",
        default_max_tokens: capability.default_max_tokens,
        upstream_stream: true,
    }
    .encode(&ready, &mut request)?;
    Ok(serde_json::from_slice(&lease_bytes(&lease)).unwrap())
}

#[test]
fn codex_declarations_reach_messages_in_order() {
    let sent = encode(&codex()).unwrap();
    assert_eq!(
        sent,
        json!({
            "model":"alias","stream":true,"max_tokens":4096,
            "system":[{"type":"text","text":"Help with code."},{"type":"text","text":"Be brief."}],
            "messages":[{"role":"user","content":[{"type":"text","text":"Close the agent."}]}],
            "thinking":{"type":"enabled","budget_tokens":4095},
            "tools":[
                {"name":"multi_agent_v1__close_agent_2","description":"Close an agent.","strict":false,
                 "input_schema":{"type":"object","properties":{"target":{"type":"string"}},"required":["target"]}},
                {"name":"multi_agent_v1__close_agent","input_schema":{"type":"object"}},
                {"name":"notes","description":"Take a note.","input_schema":{
                    "type":"object","properties":{"input":{"type":"string"}},"required":["input"]}}
            ],
            "tool_choice":{"type":"auto","disable_parallel_tool_use":false}
        })
    );
}

#[test]
fn additional_tools_join_the_declarations_without_adding_messages() {
    let notes = json!({"type":"custom","name":"notes"});
    let group = json!({"type":"namespace","name":"files","tools":[{"type":"function","name":"read"}]});
    let user = json!({"role":"user","content":"Read the notes."});
    let extra = json!({"type":"additional_tools","tools":[notes,group]});
    let first = json!({"model":"m","input":[extra,user]});
    let mut expected = json!({"model":"m","tools":[notes,group],"input":[user]});
    assert_eq!(encode(&first).unwrap(), encode(&expected).unwrap());

    let plain = json!({"type":"function","name":"files__read"});
    let later = json!({"model":"m","tools":[plain],"input":[user,extra]});
    expected["tools"] = json!([plain, notes, group]);
    assert_eq!(encode(&later).unwrap(), encode(&expected).unwrap());
}

fn calls() -> [Value; 2] {
    [
        json!({"type":"function_call","name":"close_agent","namespace":"multi_agent_v1","call_id":"call_a",
            "arguments":"{\"target\":\"a\"}","status":"completed"}),
        json!({"type":"custom_tool_call","name":"notes","call_id":"call_b","input":"one\ntwo","status":"completed"}),
    ]
}

#[test]
fn second_turn_pairs_the_results_by_call_id() {
    let mut body = codex();
    let input = body["input"].as_array_mut().unwrap();
    input.extend(calls());
    input.push(json!({"type":"custom_tool_call_output","call_id":"call_b","output":"saved"}));
    input.push(json!({"type":"function_call_output","call_id":"call_a","output":"closed"}));
    let sent = encode(&body).unwrap();
    assert_eq!(
        sent["messages"],
        json!([
            {"role":"user","content":[{"type":"text","text":"Close the agent."}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_a","name":"multi_agent_v1__close_agent_2","input":{"target":"a"}}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_b","name":"notes","input":{"input":"one\ntwo"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_b","content":"saved"}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_a","content":"closed"}]}
        ])
    );
}

#[test]
fn forced_and_allowed_choices_use_the_declared_wire_names() {
    let mut body = codex();
    body.as_object_mut().unwrap().remove("reasoning");
    let function = json!({"type":"function","namespace":"multi_agent_v1","name":"close_agent"});
    let custom = json!({"type":"custom","name":"notes"});
    for (choice, name) in [(&function, "multi_agent_v1__close_agent_2"), (&custom, "notes")] {
        body["tool_choice"] = choice.clone();
        let forced = json!({"type":"tool","name":name,"disable_parallel_tool_use":false});
        assert_eq!(encode(&body).unwrap()["tool_choice"], forced);
        body["tool_choice"] = json!({"type":"allowed_tools","mode":"required","tools":[choice]});
        let sent = encode(&body).unwrap();
        assert_eq!(sent["tool_choice"], forced);
        assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
        assert_eq!(sent["tools"][0]["name"], name);
    }
    body["tool_choice"] = json!({"type":"allowed_tools","mode":"auto","tools":[custom,function]});
    let sent = encode(&body).unwrap();
    assert_eq!(sent["tool_choice"]["type"], "auto");
    let names: Vec<_> = sent["tools"].as_array().unwrap().iter().map(|t| &t["name"]).collect();
    assert_eq!(names, ["multi_agent_v1__close_agent_2", "notes"]);
    body["tool_choice"] = json!({"type":"function","name":"close_agent"});
    assert!(matches!(encode(&body), Err(codec::Error::Schema)));
    body["tool_choice"] = json!({"type":"web_search"});
    assert!(matches!(encode(&body), Err(codec::Error::Unsupported)));
}

#[test]
fn hosted_only_allow_list_omits_optional_choice_and_rejects_required() {
    let mut body = json!({"model":"m","input":"hi","parallel_tool_calls":true,
        "tools":[{"type":"custom","name":"notes"},{"type":"web_search"}],
        "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"web_search"}]}});
    let sent = encode(&body).unwrap();
    assert!(sent.get("tools").is_none());
    assert!(sent.get("tool_choice").is_none());
    body["tool_choice"]["mode"] = json!("required");
    assert!(matches!(encode(&body), Err(codec::Error::Unsupported)));
}

#[test]
fn namespaced_patch_has_one_text_input_and_a_legal_name() {
    let namespace = "tools.".repeat(14);
    let body = json!({"model":"m","input":"patch","tools":[{"type":"namespace","name":namespace,"tools":[
        {"type":"custom","name":"apply_patch","format":{"type":"grammar","definition":"start: patch"}}]}],
        "tool_choice":{"type":"custom","name":"apply_patch","namespace":namespace}});
    let sent = encode(&body).unwrap();
    let tool = &sent["tools"][0];
    let name = tool["name"].as_str().unwrap();
    assert_eq!(name.len(), 64);
    assert!(name.ends_with("__apply_patch") && !name.contains('.'));
    assert_eq!(sent["tool_choice"], json!({"type":"tool","name":name}));
    assert_eq!(tool["input_schema"]["required"], json!(["input"]));
    assert_eq!(tool["input_schema"]["properties"]["input"]["type"], "string");
    assert!(tool["description"].as_str().unwrap().contains("start: patch"));
}

fn tool_stream() -> String {
    let mut out = String::new();
    let mut send = |event: Value| {
        let kind = event["type"].as_str().unwrap();
        out.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
    };
    send(
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":SONNET,
        "content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
    );
    for (index, id, name, fragments) in [
        (
            0,
            "call_a",
            "multi_agent_v1__close_agent_2",
            [r#"{"target":"#, r#""a"}"#],
        ),
        (1, "call_b", "notes", [r#"{"input":"one\"#, r#"ntwo"}"#]),
    ] {
        send(json!({"type":"content_block_start","index":index,
            "content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}));
        for fragment in fragments {
            send(json!({"type":"content_block_delta","index":index,
                "delta":{"type":"input_json_delta","partial_json":fragment}}));
        }
        send(json!({"type":"content_block_stop","index":index}));
    }
    send(
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":5}}),
    );
    send(json!({"type":"message_stop"}));
    out
}

async fn answer(mode: BodyMode) -> String {
    let upstream = StreamUpstream::start([Reply::sse(tool_stream())]).await;
    let fixture = Fixture::new(&upstream, SONNET);
    let mut request = fixture.streams.request();
    let mut ingress = ingress(&fixture.streams, &mut request);
    let mut body = codex();
    body["stream"] = json!(mode == BodyMode::Streaming);
    body["max_output_tokens"] = json!(4096);
    let (started, id) = fixture
        .start(&mut ingress, &mut request, &serde_json::to_vec(&body).unwrap())
        .await;
    let mut started = started.unwrap();
    started.producer.await.unwrap().unwrap();
    let mut egress = support::responses_egress(&mut started.stream, Operation::Generate, mode).unwrap();
    let mut out = Vec::new();
    fixture.deliver(id, &mut started.stream, &mut egress, &mut out).await;
    String::from_utf8(out).unwrap()
}

fn check_calls(response: &Value) {
    let mut items: Vec<_> = response["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item.get("call_id").is_some())
        .cloned()
        .collect();
    for item in &mut items {
        item.as_object_mut().unwrap().remove("id");
    }
    assert_eq!(items, calls());
}

#[tokio::test]
async fn buffered_response_restores_the_client_calls() {
    let body = answer(BodyMode::Buffered).await;
    check_calls(&serde_json::from_str(&body).unwrap());
}

#[tokio::test]
async fn streamed_response_decodes_custom_input_across_an_escape() {
    let events = sse(&answer(BodyMode::Streaming).await);
    let deltas: Vec<_> = events
        .iter()
        .filter(|(kind, _)| kind == "response.custom_tool_call_input.delta")
        .map(|(_, event)| event["delta"].as_str().unwrap())
        .collect();
    assert_eq!(deltas, ["one", "\ntwo"]);
    let completed = events.iter().find(|(kind, _)| kind == "response.completed").unwrap();
    check_calls(&completed.1["response"]);
}
