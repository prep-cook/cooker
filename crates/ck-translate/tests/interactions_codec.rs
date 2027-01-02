//! The Interactions upstream codec (ck-provider `codec::interactions`) against the recorded Go
//! pair goldens (`fixtures/pairs/{openai,claude,gemini}-interactions.json`,
//! CLIProxyAPI 6fecc6e): each client request runs through its client ingress, the destination
//! fence and the Interactions request egress; each recorded Interactions response runs through
//! the Interactions response ingress and the client's egress. Judged by semantic equivalence:
//! equal JSON values with ids and times masked; every case that differs
//! is listed with its reason.

#[path = "interactions/response.rs"]
mod response;
#[path = "interactions/search.rs"]
mod search;
mod support;

use ck_provider::codec::event::Direction;
use ck_provider::codec::interactions::request::{Egress, InteractionsCapability};
use ck_provider::codec::{ClientCapability, Operation, RequestEgress, RequestIngress};
use serde_json::{Value, json};
use support::{Streams, identity};
const LIMIT: u64 = 1 << 22;
const FILES: &[(&str, &str)] = &[
    ("openai", include_str!("fixtures/pairs/openai-interactions.json")),
    ("claude", include_str!("fixtures/pairs/claude-interactions.json")),
    ("gemini", include_str!("fixtures/pairs/gemini-interactions.json")),
];

fn fixtures(path: &str) -> Vec<(&'static str, String, Value)> {
    let mut out = vec![];
    for &(client, raw) in FILES {
        let all: Value = serde_json::from_str(raw).unwrap();
        for (n, f) in all["fixtures"].as_array().unwrap().iter().enumerate() {
            if f["path"] == path {
                out.push((
                    client,
                    format!("{client}:{}:{n}", f["name"].as_str().unwrap()),
                    f.clone(),
                ));
            }
        }
    }
    out
}

/// What one request fixture gave.
enum Outcome {
    /// The client's own ingress refuses the request whatever the destination.
    ClientRefuses(String),
    /// The Interactions fence refuses it.
    FenceRefuses(String),
    /// The encoded Interactions body.
    Body(Value),
}

/// Runs a client request through its ingress, the Interactions fence and the egress.
fn encode_request(streams: &Streams, client: &str, model: &str, stream: bool, body: &[u8]) -> Outcome {
    use ck_translate::{anthropic, chat, gemini, responses};
    let store = &streams.store;
    let id = || identity(Direction::Request);
    let op = Operation::Generate;
    let egress = Egress {
        model,
        upstream_stream: stream,
    };
    let encoded = match client {
        "openai" => run(streams, body, egress, |w| {
            chat::request::Ingress::new(w, store, id(), op, LIMIT)
        }),
        "claude" => run(streams, body, egress, |w| {
            anthropic::request::Ingress::new(w, store, id(), op, LIMIT)
        }),
        "gemini" => run(streams, body, egress, |w| {
            gemini::request::Ingress::new(w, store, id(), op, model, LIMIT)
        }),
        "responses" => run(streams, body, egress, |w| {
            responses::request::Ingress::new(w, store, id(), op, LIMIT)
        }),
        other => panic!("no client {other}"),
    };
    let lease = match encoded {
        Ok(lease) => lease,
        Err(outcome) => return outcome,
    };
    let bytes = ck_provider::gemini_interactions_exec::summarized(lease_bytes(&lease), body, client, model);
    match serde_json::from_slice(&bytes) {
        Ok(v) => Outcome::Body(v),
        Err(e) => Outcome::FenceRefuses(format!("invalid JSON {e}: {}", String::from_utf8_lossy(&bytes))),
    }
}

fn run<I: RequestIngress>(
    streams: &Streams,
    body: &[u8],
    egress: Egress<'_>,
    new: impl Fn(&mut ck_stream::Writer) -> ck_provider::codec::Result<I>,
) -> Result<ck_stream::ScratchLease, Outcome> {
    let start = |writer: &mut ck_stream::Writer| -> Result<I, Outcome> {
        let mut ingress = new(writer).map_err(|e| Outcome::ClientRefuses(format!("new: {e}")))?;
        ingress
            .advance(writer, body)
            .map_err(|e| Outcome::ClientRefuses(format!("advance: {e}")))?;
        Ok(ingress)
    };
    let mut owner = streams.request();
    let mut ingress = start(&mut owner)?;
    let validated = match ingress.finish(&mut owner, &InteractionsCapability) {
        Ok(request) => request,
        Err(e) => {
            // Distinguish a malformed client request from a destination refusal.
            let mut writer = streams.request();
            return if start(&mut writer)?.finish(&mut writer, &ClientCapability).is_err() {
                Err(Outcome::ClientRefuses(format!("fence: {e}")))
            } else {
                Err(Outcome::FenceRefuses(format!("fence: {e}")))
            };
        }
    };
    egress
        .encode(&validated, &mut owner)
        .map_err(|e| Outcome::FenceRefuses(format!("encode: {e}")))
}

fn lease_bytes(lease: &ck_stream::ScratchLease) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

/// `tools` sorted by their JSON: the Gemini ingress keeps function declarations and built-in
/// tools apart, so the egress cannot restore their interleaving; the order of declarations
/// carries no meaning.
fn sort_tools(v: &mut Value) {
    if let Some(tools) = v.get_mut("tools").and_then(Value::as_array_mut) {
        tools.sort_by_key(|t| (t["name"].to_string(), t["type"].to_string()));
    }
}

/// The JSON paths where `a` and `b` differ.
fn diff(a: &Value, b: &Value, path: &str, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (k, v) in x {
                match y.get(k) {
                    Some(w) => diff(v, w, &format!("{path}.{k}"), out),
                    None => out.push(format!("{path}.{k} only ours")),
                }
            }
            for k in y.keys().filter(|k| !x.contains_key(*k)) {
                out.push(format!("{path}.{k} only go"));
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (v, w)) in x.iter().zip(y).enumerate() {
                diff(v, w, &format!("{path}[{i}]"), out);
            }
        }
        (Value::Number(x), Value::Number(y)) if x.as_f64() == y.as_f64() => {}
        _ if a == b => {}
        _ => out.push(format!("{path}: ours {a} go {b}")),
    }
}

/// A fixture input made acceptable to the client protocol's own schema where the Go unit test
/// left out what that protocol requires: a missing `model` gets the fixture's model, and a
/// Claude request without `max_tokens` gets one, removed again from the encoded body.
fn adapt(client: &str, model: &str, input: &str) -> (Vec<u8>, bool) {
    let Ok(Value::Object(mut root)) = serde_json::from_str::<Value>(input) else {
        return (input.as_bytes().to_vec(), false);
    };
    let mut injected_max = false;
    if client != "gemini" && !root.contains_key("model") {
        root.insert("model".into(), Value::String(model.into()));
    }
    if client == "claude" && !root.contains_key("max_tokens") {
        root.insert("max_tokens".into(), Value::from(4096));
        injected_max = true;
    }
    (serde_json::to_vec(&Value::Object(root)).unwrap(), injected_max)
}

/// Compare the recorded controls in the wire format that Interactions accepts.
fn current_controls(go: &mut Value) {
    if let Some(choice) = go.pointer_mut("/generation_config/tool_choice") {
        if choice == "required" {
            *choice = json!("any");
        } else if choice["type"] == "function" {
            let name = choice.get("function").unwrap_or(choice)["name"].as_str().unwrap();
            *choice = allowed("any", &[name]);
        } else if choice["type"] == "allowed_tools" {
            let name = choice["allowed_tools"]["tools"][0]["function"]["name"]
                .as_str()
                .unwrap();
            *choice = allowed("any", &[name]);
        } else if choice.is_null() {
            go.as_object_mut().unwrap().remove("generation_config");
        }
    }
    if let Some(format) = go.get_mut("response_format") {
        let schema = format["json_schema"]["schema"].clone();
        *format = json!({"type":"text","mime_type":"application/json"});
        if !schema.is_null() {
            format["schema"] = schema;
        }
    }
    if go["generation_config"]["response_mime_type"] == "application/json" {
        let config = go["generation_config"].as_object_mut().unwrap();
        config.remove("response_mime_type");
        go["response_format"] = if config.remove("response_schema").is_some() {
            json_format()
        } else {
            json!({"type":"text","mime_type":"application/json"})
        };
    }
}

fn request_diff(client: &str, id: &str, ours: &Value, go: Option<&Value>, injected_max: bool) -> Vec<String> {
    let mut ours = ours.clone();
    if injected_max && let Some(g) = ours.get_mut("generation_config").and_then(Value::as_object_mut) {
        g.remove("max_output_tokens");
        if g.is_empty() {
            ours.as_object_mut().unwrap().remove("generation_config");
        }
    }
    let mut paths = vec![];
    match go {
        Some(go) => {
            let mut go = go.clone();
            current_controls(&mut go);
            add_expected_call_signature(id, &mut go);
            if client == "gemini" {
                sort_tools(&mut ours);
                sort_tools(&mut go);
                for step in go["input"].as_array_mut().into_iter().flatten() {
                    if step["type"] == "function_call"
                        && let Some(id) = step.as_object_mut().unwrap().remove("call_id")
                    {
                        step["id"] = id;
                    }
                }
            }
            diff(&ours, &go, "", &mut paths)
        }
        None => paths.push("go output is not JSON".into()),
    }
    paths
}

#[test]
fn request_goldens_through_the_interactions_egress() {
    let streams = Streams::new();
    let mut report = String::new();
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let mut differing = vec![];
    for path in ["request", "request_compat"] {
        for (client, id, f) in fixtures(path) {
            let model = f["model"].as_str().unwrap_or("m");
            let stream = f["stream"].as_bool().unwrap_or(false);
            let go_error = f.get("request_error").and_then(Value::as_str);
            // `bytes`: each character of the recorded strings is one byte (invalid UTF-8).
            let raw = f["bytes"].as_bool().unwrap_or(false);
            let bytes = |s: &str| -> Vec<u8> {
                if raw {
                    s.chars().map(|c| c as u32 as u8).collect()
                } else {
                    s.as_bytes().to_vec()
                }
            };
            let go: Option<Value> = f["outputs"][0][0]
                .as_str()
                .and_then(|s| serde_json::from_slice(String::from_utf8_lossy(&bytes(s)).as_bytes()).ok());
            let input = f["input"].as_str().unwrap_or("");
            let (body, injected_max) = if raw {
                (bytes(input), false)
            } else {
                adapt(client, model, input)
            };
            let outcome = encode_request(&streams, client, model, stream, &body);
            let class = match (&outcome, go_error) {
                (Outcome::FenceRefuses(_), Some(_)) => "both_refuse".to_owned(),
                (Outcome::ClientRefuses(_), Some(_)) => "both_refuse_client".to_owned(),
                (Outcome::Body(_), Some(_)) => "go_refuses_only".to_owned(),
                (Outcome::ClientRefuses(_), None) => "client_refuses".to_owned(),
                (Outcome::FenceRefuses(_), None) => "fence_refuses".to_owned(),
                (Outcome::Body(ours), None) => {
                    let paths = request_diff(client, &id, ours, go.as_ref(), injected_max);
                    if paths.is_empty() {
                        "equal".to_owned()
                    } else {
                        if let Some(mut expected) = system_turn_body(&id) {
                            add_expected_call_signature(&id, &mut expected);
                            assert_eq!(ours, &expected, "{id}");
                        } else {
                            differing.push(id.clone());
                        }
                        report.push_str(&format!("DIFF {path} {id}\n  {}\n  IN {input}\n", paths.join("\n  ")));
                        "differs".to_owned()
                    }
                }
            };
            match &outcome {
                Outcome::ClientRefuses(e) | Outcome::FenceRefuses(e) if class != "both_refuse" => {
                    report.push_str(&format!("{class} {path} {id}: {e}\n  IN {input}\n"))
                }
                Outcome::Body(v) if class == "go_refuses_only" => {
                    report.push_str(&format!("{class} {path} {id}: {v}\n"))
                }
                _ => {}
            }
            *counts.entry(format!("{path} {client} {class}")).or_default() += 1;
        }
    }
    let summary: String = counts.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
    if let Ok(file) = std::env::var("CK_REPORT") {
        std::fs::write(file, format!("{summary}\n{report}")).unwrap();
    }
    assert_eq!(summary.trim(), REQUEST_SUMMARY, "{report}");
    for id in &differing {
        assert!(
            ACCEPTED_REQUEST_DIFFERENCES.iter().any(|(name, _)| id.ends_with(name)),
            "{id}\n{report}"
        );
    }
}

/// The client rejects malformed requests before destination validation. Only the Gemini
/// fixture with two conflicting schemas fails the Interactions fence alone.
const REQUEST_SUMMARY: &str = "request claude both_refuse: 1\n\
request claude client_refuses: 140\n\
request claude differs: 5\n\
request claude equal: 172\n\
request gemini both_refuse: 1\n\
request gemini both_refuse_client: 5\n\
request gemini client_refuses: 38\n\
request gemini differs: 4\n\
request gemini equal: 121\n\
request gemini fence_refuses: 1\n\
request openai both_refuse: 6\n\
request openai both_refuse_client: 1\n\
request openai client_refuses: 93\n\
request openai equal: 183\n\
request_compat claude both_refuse: 7\n\
request_compat claude client_refuses: 90\n\
request_compat claude differs: 1\n\
request_compat claude equal: 147";

/// The recorded requests lack the placeholder now required on the first call of their turn.
fn add_expected_call_signature(id: &str, body: &mut Value) {
    let first_call = match id {
        "openai:TestConvertOpenAIRequestToInteractionsRenamesConflictingAntigravityToolCallsAndResultsInHistory:240:7"
        | "claude:TestConvertClaudeRequestToInteractions_PreservesToolAdjacencyWithInterveningSystemMessage:144:6" => 1,
        "openai:TestConvertOpenAIRequestToInteractionsMapsToolCallsAndResults:65:1"
        | "openai:TestConvertOpenAIRequestToInteractionsInfersToolNamesForOutOfOrderResults:110:2"
        | "claude:TestConvertClaudeRequestToInteractionsMapsToolUseAndResult:40:3"
        | "claude:TestConvertClaudeRequestToInteractionsInfersToolNamesForOutOfOrderResults:87:4"
        | "claude:TestConvertClaudeRequestToInteractionsPreservesImagesInToolResult:584:7"
        | "claude:messages/14:269"
        | "claude:claude-interactions/reminder-string:338"
        | "claude:claude-interactions/reminder-tail:339"
        | "claude:compat/messages/14:579" => 0,
        _ => return,
    };
    let steps = body["input"].as_array_mut().unwrap();
    assert_eq!(steps[first_call]["type"], "function_call", "{id}");
    steps.insert(
        first_call,
        json!({"type":"thought","signature":"skip_thought_signature_validator"}),
    );
}

/// Interactions keeps instructions outside `input`, so no reminder splits a call from its result.
fn system_turn_body(id: &str) -> Option<Value> {
    match id {
        "claude:TestConvertClaudeRequestToInteractions_PreservesToolAdjacencyWithInterveningSystemMessage:144:6" => {
            Some(json!({
                "model":"gemini-3.1-flash-lite", "generation_config":{"max_output_tokens":4096},
                "system_instruction":"Context reminder between tool_use and tool_result",
                "input":[
                    {"type":"user_input","content":[{"type":"text","text":"Execute tools"}]},
                    {"type":"function_call","name":"tool_one","arguments":{"a":1},"id":"call_1"},
                    {"type":"function_call","name":"tool_two","arguments":{"b":2},"id":"call_2"},
                    {"type":"function_result","call_id":"call_1","result":"result 1","name":"tool_one"},
                    {"type":"function_result","call_id":"call_2","result":"result 2","name":"tool_two"},
                    {"type":"user_input","content":[{"type":"text","text":"Now summarize"}]}
                ]
            }))
        }
        "claude:claude-interactions/reminder-string:338" => Some(json!({
            "model":"gemini-2.5-pro", "generation_config":{"max_output_tokens":4096},
            "system_instruction":"r", "stream":true,
            "input":[
                {"type":"function_call","name":"a","arguments":{},"id":"t1"},
                {"type":"user_input","content":[{"type":"text","text":"plain"}]}
            ]
        })),
        "claude:claude-interactions/reminder-tail:339" => Some(json!({
            "model":"gemini-2.5-pro", "generation_config":{"max_output_tokens":4096},
            "system_instruction":"tail reminder",
            "input":[{"type":"function_call","name":"a","arguments":{},"id":"t1"}]
        })),
        _ => None,
    }
}

/// The Interactions body of `body` sent by `client`, or `None` when the fence refuses it.
fn sent(client: &str, body: &Value) -> Option<Value> {
    let bytes = serde_json::to_vec(body).unwrap();
    match encode_request(&Streams::new(), client, "gemini-2.5-pro", false, &bytes) {
        Outcome::Body(v) => Some(v),
        Outcome::FenceRefuses(e) => {
            assert!(e.starts_with("fence:"), "{body}: {e}");
            None
        }
        Outcome::ClientRefuses(e) => panic!("{body}: {e}"),
    }
}

fn allowed(mode: &str, tools: &[&str]) -> Value {
    json!({"allowed_tools":{"mode":mode,"tools":tools}})
}

fn json_format() -> Value {
    json!({"type":"text","mime_type":"application/json","schema":{"type":"object"}})
}

#[test]
fn chat_sends_a_named_tool_and_json_schema() {
    let function = json!({"type":"function","function":{"name":"f"}});
    let out = sent(
        "openai",
        &json!({"model":"m","messages":[{"role":"user","content":"hi"}],
        "tools":[function],"tool_choice":function,
        "response_format":{"type":"json_schema","json_schema":{"name":"n","strict":true,"schema":{"type":"object"}}}}),
    )
    .unwrap();
    assert_eq!(out["generation_config"]["tool_choice"], allowed("any", &["f"]));
    assert_eq!(out["response_format"], json_format());
}

#[test]
fn a_responses_client_keeps_its_effort_tool_choice_and_format() {
    let tools = json!([{"type":"function","name":"f","parameters":{"type":"object"}}]);
    let out = sent(
        "responses",
        &json!({"model":"m","input":"hi","tools":tools,"tool_choice":"required",
            "reasoning":{"effort":"High"},
            "text":{"format":{"type":"json_schema","name":"n","strict":true,"schema":{"type":"object"}}}}),
    )
    .unwrap();
    assert_eq!(out["generation_config"]["thinking_level"], "high");
    assert_eq!(out["generation_config"]["tool_choice"], "any");
    assert_eq!(out["response_format"], json_format());

    let choice = |choice: Value| {
        sent(
            "responses",
            &json!({"model":"m","input":"hi","tools":tools,"tool_choice":choice}),
        )
    };
    let named = json!({"type":"function","name":"f"});
    assert_eq!(
        choice(named.clone()).unwrap()["generation_config"]["tool_choice"],
        allowed("any", &["f"])
    );
    for (mode, expected) in [("required", "any"), ("auto", "auto")] {
        let list = json!({"type":"allowed_tools","mode":mode,"tools":[named]});
        assert_eq!(
            choice(list).unwrap()["generation_config"]["tool_choice"],
            allowed(expected, &["f"])
        );
    }
}

#[test]
fn gemini_and_claude_clients_keep_their_tool_choice() {
    let gemini = |calling: Value| {
        sent(
            "gemini",
            &json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
                "tools":[{"functionDeclarations":[{"name":"f"},{"name":"g"}]}],
                "toolConfig":{"functionCallingConfig":calling}}),
        )
    };
    let choice = |calling: Value| gemini(calling).unwrap()["generation_config"]["tool_choice"].clone();
    assert_eq!(choice(json!({"mode":"NONE"})), "none");
    assert_eq!(choice(json!({"mode":"ANY"})), "any");
    assert_eq!(
        choice(json!({"mode":"ANY","allowedFunctionNames":["f"]})),
        allowed("any", &["f"])
    );
    assert_eq!(choice(json!({"mode":"VALIDATED"})), Value::Null);
    assert_eq!(
        choice(json!({"mode":"ANY","allowedFunctionNames":["f","g"]})),
        allowed("any", &["f", "g"])
    );

    let out = sent(
        "claude",
        &json!({"model":"m","max_tokens":16,"messages":[{"role":"user","content":"hi"}],
            "tools":[{"name":"f","input_schema":{"type":"object"}}],"tool_choice":{"type":"none"},
            "output_config":{"format":{"type":"json_schema","schema":{"type":"object"}}}}),
    )
    .unwrap();
    assert_eq!(out["generation_config"]["tool_choice"], "none");
    assert_eq!(out["response_format"], json_format());
}

#[test]
fn gemini_sends_modalities_and_a_top_level_schema() {
    for (key, kind) in [("responseSchema", "OBJECT"), ("responseJsonSchema", "object")] {
        let out = sent(
            "gemini",
            &json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
                "generationConfig":{"responseModalities":["TEXT"],"responseMimeType":"application/json",key:{"type":kind}}}),
        )
        .unwrap();
        assert_eq!(out["generation_config"], json!({"response_modalities":["TEXT"]}));
        assert_eq!(out["response_format"], json_format());
    }
}

#[test]
fn devin_refuses_a_forced_tool_choice_and_structured_output() {
    let accepted = |extra: Value| {
        let mut body = json!({"model":"m","messages":[{"role":"user","content":"hi"}],
            "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let streams = Streams::new();
        let mut owner = streams.request();
        let id = identity(Direction::Request);
        let mut ingress =
            ck_translate::chat::request::Ingress::new(&mut owner, &streams.store, id, Operation::Generate, LIMIT)
                .unwrap();
        ingress
            .advance(&mut owner, &serde_json::to_vec(&body).unwrap())
            .unwrap();
        ingress.finish(&mut owner, &ck_provider::DevinCapability).is_ok()
    };
    assert!(accepted(
        json!({"tool_choice":"auto","response_format":{"type":"text"}})
    ));
    assert!(!accepted(json!({"tool_choice":"required"})));
    assert!(!accepted(json!({"tool_choice":"none"})));
    assert!(accepted(json!({"tools":[],"tool_choice":"none"})));
    assert!(!accepted(
        json!({"tool_choice":{"type":"function","function":{"name":"f"}}})
    ));
    assert!(!accepted(json!({"response_format":{"type":"json_object"}})));
}

#[test]
fn a_long_sandbox_tool_name_is_renamed_in_the_declaration_and_the_history() {
    let long = "external_".repeat(40) + "read_file";
    let body = json!({"model":"m","messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","tool_calls":[{"id":"c1","type":"function",
                "function":{"name":long,"arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c1","content":"done"}],
        "tools":[{"type":"function","function":{"name":long,"parameters":{"type":"object"}}}]});
    let bytes = serde_json::to_vec(&body).unwrap();
    let Outcome::Body(out) = encode_request(&Streams::new(), "openai", "antigravity-preview", false, &bytes) else {
        panic!("refused {body}");
    };
    let renamed = json!(format!("external_{long}"));
    assert_eq!(out["tools"][0]["name"], renamed, "{out}");
    let mut steps = out["input"].as_array().unwrap().iter();
    let call = steps.find(|step| step["type"] == "function_call").unwrap();
    assert_eq!(call["name"], renamed, "{out}");
}

const KEPT_NONE: &str = "a Claude client's `none` choice: Go dropped it, leaving the model free to call";

/// Request cases whose body differs from Go's, with the reason each is accepted.
const ACCEPTED_REQUEST_DIFFERENCES: &[(&str, &str)] = &[
    (r#"tools/choice/{"type":"none"}:291"#, KEPT_NONE),
    ("claude-interactions/choice/none:331", KEPT_NONE),
    (
        "TestConvertGeminiRequestToInteractionsFunctionCall:559:1",
        "the call and result share a generated ID",
    ),
    (
        "gemini/15:130",
        "the thought keeps its signature and the call and result carry their generated ID",
    ),
    (
        "gemini-interactions/config/thinking:148",
        "generationConfig keys holding sjson path syntax (`a.b`, `xY*z`): Go's sjson nested `a.b` \
         as {a:{b}} and dropped `x_y*z`; the egress writes the snake-cased key as it is",
    ),
    (
        "gemini-interactions/tools/none:160",
        "a Gemini tools entry with no known tool (`{\"x\":1}`): Go sent the raw entries; the \
         ingress keeps no unknown tool kind, so the egress writes no tools",
    ),
    (
        "TestConvertClaudeRequestToInteractionsWithCompatPreservesEmptyThinking:17:compat:599",
        "the is-compat pair variant kept an empty thinking block as an empty thought; the codec \
         has no with_compat variant (pairs-audit Q2, design §3 2026-11-20) and drops empty thinking",
    ),
];
