//! The Interactions upstream codec (ck-provider `codec::interactions`) against the recorded Go
//! pair goldens of the old execution arm (`fixtures/pairs/{openai,claude,gemini}-interactions.json`,
//! CLIProxyAPI 6fecc6e): each client request runs through its client ingress, the destination
//! fence and the Interactions request egress; each recorded Interactions response runs through
//! the Interactions response ingress and the client's egress. Judged by semantic equivalence:
//! equal JSON values with ids and times masked; every case that differs
//! is listed with its reason.

#[path = "interactions/response.rs"]
mod response;
mod support;

use ck_provider::codec::event::Direction;
use ck_provider::codec::interactions::request::{Egress, InteractionsCapability};
use ck_provider::codec::{ClientCapability, Operation, RequestEgress, RequestIngress, encode};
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

/// The internal document a client request decodes to, as JSON (media references unresolved).
fn internal(streams: &Streams, client: &str, model: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    let mut owner = streams.request();
    let id = identity(Direction::Request);
    let store = &streams.store;
    macro_rules! run {
        ($ingress:expr) => {{
            let mut ingress = $ingress.map_err(|e| format!("new: {e}"))?;
            ingress.advance(&mut owner, body).map_err(|e| format!("advance: {e}"))?;
            ingress
                .finish(&mut owner, &ClientCapability)
                .map_err(|e| format!("fence: {e}"))?;
            ingress.into_request().map_err(|e| format!("request: {e}"))?
        }};
    }
    let request = match client {
        "openai" => run!(ck_translate::chat::request::Ingress::new(
            &mut owner,
            store,
            id,
            Operation::Generate,
            LIMIT
        )),
        "claude" => run!(ck_translate::anthropic::request::Ingress::new(
            &mut owner,
            store,
            id,
            Operation::Generate,
            LIMIT
        )),
        "gemini" => run!(ck_translate::gemini::request::Ingress::new(
            &mut owner,
            store,
            id,
            Operation::Generate,
            model,
            LIMIT
        )),
        other => panic!("no client {other}"),
    };
    let doc = &request.document;
    encode::owned(|e| doc.write(doc.root(), e), |_| true)
        .map(Option::unwrap)
        .map_err(|e| format!("write: {e}"))
}

/// Prints the internal documents of the first `CK_DUMP_LIMIT` request fixtures whose name
/// contains `CK_DUMP` (a development aid; not part of the suite).
#[test]
#[ignore = "development aid"]
fn dump_internal_requests() {
    let filter = std::env::var("CK_DUMP").unwrap_or_default();
    let limit: usize = std::env::var("CK_DUMP_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let streams = Streams::new();
    let mut shown = 0;
    for (client, id, f) in fixtures("request") {
        if !id.contains(&filter) || shown >= limit {
            continue;
        }
        shown += 1;
        let model = f["model"].as_str().unwrap_or("m");
        let input = f["input"].as_str().unwrap_or("");
        println!("== {id}\nIN  {input}");
        match internal(&streams, client, model, &adapt(client, model, input).0) {
            Ok(doc) => println!("DOC {}", String::from_utf8_lossy(&doc)),
            Err(e) => println!("ERR {e}"),
        }
        println!("GO  {}", f["outputs"][0][0].as_str().unwrap_or("<none>"));
    }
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
    let mut owner = streams.request();
    let id = identity(Direction::Request);
    let store = &streams.store;
    macro_rules! run {
        ($new:expr) => {{
            let mut ingress = match $new {
                Ok(i) => i,
                Err(e) => return Outcome::ClientRefuses(format!("new: {e}")),
            };
            if let Err(e) = ingress.advance(&mut owner, body) {
                return Outcome::ClientRefuses(format!("advance: {e}"));
            }
            match ingress.finish(&mut owner, &InteractionsCapability) {
                Ok(validated) => {
                    let egress = Egress {
                        model,
                        upstream_stream: stream,
                    };
                    match egress.encode(&validated, &mut owner) {
                        Ok(lease) => {
                            let bytes = ck_provider::gemini_interactions_exec::summarized(
                                lease_bytes(&lease),
                                body,
                                client,
                                model,
                            );
                            match serde_json::from_slice(&bytes) {
                                Ok(v) => Outcome::Body(v),
                                Err(e) => Outcome::FenceRefuses(format!(
                                    "invalid JSON {e}: {}",
                                    String::from_utf8_lossy(&bytes)
                                )),
                            }
                        }
                        Err(e) => Outcome::FenceRefuses(format!("encode: {e}")),
                    }
                }
                Err(e) => {
                    // Whether the client fence alone refuses it too.
                    let client_refuses = internal(streams, client, model, body).is_err();
                    if client_refuses {
                        Outcome::ClientRefuses(format!("fence: {e}"))
                    } else {
                        Outcome::FenceRefuses(format!("fence: {e}"))
                    }
                }
            }
        }};
    }
    match client {
        "openai" => run!(ck_translate::chat::request::Ingress::new(
            &mut owner,
            store,
            id,
            Operation::Generate,
            LIMIT
        )),
        "claude" => run!(ck_translate::anthropic::request::Ingress::new(
            &mut owner,
            store,
            id,
            Operation::Generate,
            LIMIT
        )),
        "gemini" => run!(ck_translate::gemini::request::Ingress::new(
            &mut owner,
            store,
            id,
            Operation::Generate,
            model,
            LIMIT
        )),
        other => panic!("no client {other}"),
    }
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

/// Every I-class request fixture through the Interactions egress, classified; the summary and
/// the differing cases go to `$CK_REPORT` when it is set.
fn request_diff(client: &str, ours: &Value, go: Option<&Value>, injected_max: bool) -> Vec<String> {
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
            if client == "gemini" {
                sort_tools(&mut ours);
                sort_tools(&mut go);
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
                    let paths = request_diff(client, ours, go.as_ref(), injected_max);
                    if paths.is_empty() {
                        "equal".to_owned()
                    } else {
                        if let Some(expected) = system_turn_body(&id) {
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

/// The request classes. `client_refuses`: the client protocol's own ingress refuses the
/// request (malformed JSON, invalid UTF-8, a schema member of the wrong type, a Claude request
/// without `max_tokens` the adapter could not fill; every text route decodes through the codec
/// first); `both_refuse*`: Go
/// and the codec both refuse; `equal`: the same JSON value as Go's (tools of a Gemini client
/// compared as a set). No case is refused by the Interactions fence alone, and none that Go
/// refused is encoded. The client accepts the reminder in compatibility case 617, but
/// Interactions still refuses its user turn containing only a `container_upload`.
const REQUEST_SUMMARY: &str = "request claude both_refuse: 1\n\
request claude client_refuses: 140\n\
request claude differs: 3\n\
request claude equal: 174\n\
request gemini both_refuse: 1\n\
request gemini both_refuse_client: 5\n\
request gemini client_refuses: 38\n\
request gemini differs: 3\n\
request gemini equal: 123\n\
request openai both_refuse: 6\n\
request openai both_refuse_client: 1\n\
request openai client_refuses: 93\n\
request openai equal: 183\n\
request_compat claude both_refuse: 7\n\
request_compat claude client_refuses: 90\n\
request_compat claude differs: 1\n\
request_compat claude equal: 147";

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

/// Request cases whose body differs from Go's, with the reason each is accepted.
const ACCEPTED_REQUEST_DIFFERENCES: &[(&str, &str)] = &[
    (
        "gemini/15:130",
        "a Gemini client's signed thought: Go sent its text alone; the egress sends its signature too",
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
