//! Requests whose names and IDs are matched against each other, long and many enough that
//! comparing every pair would take minutes.
use crate::codec::{
    Capability, Error, Operation, RequestEgress, RequestFence, RequestView, Result,
    chat::request_schema,
    document::Document,
    gemini::request::{Egress as GeminiEgress, GeminiCapability},
    interactions::request::{Egress as InteractionsEgress, InteractionsCapability},
    media::Registry,
    responses::request::ResponsesCapability,
    source::Source,
};
use ck_stream::{FRAME_BYTES, Store, Writer};
use serde_json::{Value, json};

const MANY: usize = 2000;

/// Parses `input` as a canonical document in a pool that holds several megabytes of it.
pub(crate) fn with_document<T>(input: &Value, run: impl FnOnce(Document, &mut Writer) -> Result<T>) -> Result<T> {
    let directory = std::env::temp_dir().join(format!("ck-scale-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(4096 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.max_metadata_bytes = 64 * 1024 * 1024;
    config.header_slots = 4;
    config.workers = 1;
    let mut store = Store::with_clock(config, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let result = (|| {
        let mut owner = store.create()?;
        let mut source = Source::new(&mut owner)?;
        let body = serde_json::to_vec(input).unwrap();
        source.push_bytes(&mut owner, &body)?;
        let doc = Document::parse(&mut owner, source, body.len() as u64)?;
        run(doc, &mut owner)
    })();
    store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    result
}

/// What the destination of `capability` is sent for `input`.
fn sent(input: &Value, capability: &impl Capability, egress: &impl RequestEgress) -> Result<Value> {
    with_document(input, |document, owner| {
        let media = Registry::new(owner)?;
        let view = RequestView {
            document: &document,
            media: &media,
            operation: Operation::Generate,
        };
        let ready = RequestFence::default().end(view, capability)?;
        let lease = egress.encode(&ready, owner)?;
        let mut bytes = Vec::new();
        while bytes.len() < lease.len() {
            bytes.extend_from_slice(lease.chunk(bytes.len())?);
        }
        Ok(serde_json::from_slice(&bytes).unwrap())
    })
}

/// What the fence of `capability` says to `input`.
fn checked(input: &Value, capability: &impl Capability) -> Result<()> {
    with_document(input, |document, owner| {
        let media = Registry::new(owner)?;
        capability.validate(RequestView {
            document: &document,
            media: &media,
            operation: Operation::Generate,
        })
    })
}

fn gemini(input: &Value) -> Result<Value> {
    let egress = GeminiEgress {
        destination: "gemini",
        upstream_stream: false,
    };
    sent(input, &GeminiCapability, &egress)
}

fn interactions(input: &Value) -> Result<Value> {
    let egress = InteractionsEgress {
        model: "m",
        upstream_stream: false,
    };
    sent(input, &InteractionsCapability, &egress)
}

/// Names and IDs that differ only at their end, so that comparing two costs their length.
fn long(i: usize) -> String {
    format!("{}{i}", "n".repeat(1000))
}

fn user() -> Value {
    json!({"role":"user","content":"go"})
}

fn call(id: &str, name: &str) -> Value {
    json!({"id":id,"type":"function","arguments_format":"json","function":{"name":name,"arguments":{}}})
}

fn calls(calls: Vec<Value>) -> Value {
    json!({"role":"assistant","tool_calls":calls})
}

fn output(id: &str, content: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":content})
}

fn request(protocol: &str, messages: Vec<Value>) -> Value {
    json!({"model":"m","messages":messages,"x_ck":{"original_protocol":protocol}})
}

/// Every call in a message of its own, then the results from the last call back.
fn split_turn() -> Vec<Value> {
    let mut messages = vec![user()];
    messages.extend((0..MANY).map(|i| calls(vec![call(&long(i), &format!("f{i}"))])));
    messages.extend((0..MANY).rev().map(|i| output(&long(i), &format!("r{i}"))));
    messages
}

/// Declares [`MANY`] functions and allows the last one [`MANY`] times, then `last`.
fn allow(input: &mut Value, last: &str) {
    let function = |name: &str| json!({"type":"function","function":{"name":name}});
    input["tools"] = (0..MANY).map(|i| function(&long(i))).collect();
    let mut allowed = vec![function(&long(MANY - 1)); MANY];
    allowed.push(function(last));
    input["tool_choice"] = json!({"type":"allowed_tools","allowed_tools":{"mode":"required","tools":allowed}});
}

#[test]
fn chat_allowed_tools_are_looked_up_by_name() {
    let check = |last: &str| {
        let mut input = request("chat", vec![user()]);
        allow(&mut input, last);
        with_document(&input, |doc, owner| {
            request_schema::validate(&doc, &Registry::new(owner)?)
        })
    };
    check(&long(0)).unwrap();
    assert!(matches!(check(&long(MANY)), Err(Error::Schema)));
}

#[test]
fn responses_allowed_tools_are_looked_up_by_name() {
    let check = |last: &str| {
        let mut input = request("chat", vec![user()]);
        allow(&mut input, last);
        checked(&input, &ResponsesCapability)
    };
    check(&long(0)).unwrap();
    assert!(matches!(check(&long(MANY)), Err(Error::Unsupported)));
}

/// The split messages are one model turn: only its first call takes the marker, and the results
/// follow the order of the calls.
#[test]
fn gemini_pairs_a_long_turn_with_its_results() {
    let mut input = request("chat", split_turn());
    allow(&mut input, &long(0));
    let out = gemini(&input).unwrap();
    let turn = out["contents"][1]["parts"].as_array().unwrap();
    let results = out["contents"][2]["parts"].as_array().unwrap();
    assert_eq!((turn.len(), results.len()), (MANY, MANY));
    assert_eq!(turn[0]["thoughtSignature"], "skip_thought_signature_validator");
    assert!(turn[1..].iter().all(|part| part.get("thoughtSignature").is_none()));
    for (i, part) in results.iter().enumerate() {
        let response = &part["functionResponse"];
        assert_eq!(response["id"], long(i));
        assert_eq!(response["name"], format!("f{i}"));
        assert_eq!(response["response"]["result"], format!("r{i}"));
    }
    let allowed = &out["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"];
    assert_eq!(allowed.as_array().unwrap().len(), MANY + 1);
    allow(&mut input, &long(MANY));
    assert!(matches!(gemini(&input), Err(Error::Unsupported)));
}

#[test]
fn gemini_refuses_a_result_that_two_calls_of_the_turn_carry() {
    let messages = vec![
        user(),
        calls(vec![call("x", "first"), call("x", "second")]),
        output("x", "r"),
    ];
    assert!(matches!(gemini(&request("chat", messages)), Err(Error::Unsupported)));
}

/// The `function_result` steps of an Interactions request.
fn result_steps(out: &Value) -> Vec<&Value> {
    let steps = out["input"].as_array().unwrap();
    steps.iter().filter(|step| step["type"] == "function_result").collect()
}

#[test]
fn interactions_names_each_result_from_the_history() {
    let out = interactions(&request("chat", split_turn())).unwrap();
    let results = result_steps(&out);
    assert_eq!(results.len(), MANY);
    for (step, i) in results.iter().zip((0..MANY).rev()) {
        assert_eq!(step["call_id"], long(i));
        assert_eq!(step["name"], format!("f{i}"));
    }
}

#[test]
fn interactions_takes_the_name_of_the_last_call_before_a_result() {
    let messages = vec![
        user(),
        calls(vec![call("x", "first")]),
        output("x", "1"),
        calls(vec![call("x", "second")]),
        output("x", "2"),
    ];
    let out = interactions(&request("chat", messages)).unwrap();
    let names: Vec<_> = result_steps(&out).iter().map(|step| step["name"].clone()).collect();
    assert_eq!(names, ["first", "second"]);
}

#[test]
fn interactions_orders_a_claude_turns_results_by_its_calls() {
    let turn = (0..MANY).map(|i| call(&long(i), &format!("f{i}"))).collect();
    let results: Vec<Value> = (0..MANY)
        .rev()
        .map(|i| json!({"type":"tool_result","tool_call_id":long(i),"content":"r"}))
        .collect();
    let messages = vec![user(), calls(turn), json!({"role":"user","content":results})];
    let out = interactions(&request("anthropic", messages)).unwrap();
    let results = result_steps(&out);
    assert_eq!(results.len(), MANY);
    for (i, step) in results.iter().enumerate() {
        assert_eq!(step["call_id"], long(i));
        assert_eq!(step["name"], format!("f{i}"));
    }
}

/// One call named by a mebibyte, then `results` results that leave its name out.
fn named_once(results: usize) -> Value {
    let mut messages = vec![user(), calls(vec![call("x", &"n".repeat(1 << 20))])];
    messages.extend((0..results).map(|_| output("x", "r")));
    request("chat", messages)
}

/// The quotes around 32 names of a mebibyte take them past 32 MiB.
#[test]
fn a_long_name_repeated_past_the_limit_is_refused() {
    checked(&named_once(31), &GeminiCapability).unwrap();
    checked(&named_once(31), &InteractionsCapability).unwrap();
    let input = named_once(32);
    assert!(matches!(checked(&input, &GeminiCapability), Err(Error::Unsupported)));
    assert!(matches!(
        checked(&input, &InteractionsCapability),
        Err(Error::Unsupported)
    ));
}

#[test]
fn the_names_of_result_parts_and_namespaces_count_too() {
    let mut input = named_once(0);
    let result = json!({"type":"tool_result","tool_call_id":"x","content":"r"});
    let results = json!({"role":"user","content":vec![result; 32]});
    input["messages"].as_array_mut().unwrap().push(results);
    input["x_ck"]["original_protocol"] = json!("anthropic");
    assert!(matches!(checked(&input, &GeminiCapability), Err(Error::Unsupported)));
    assert!(matches!(
        checked(&input, &InteractionsCapability),
        Err(Error::Unsupported)
    ));

    let mut input = named_once(32);
    let function = &mut input["messages"][1]["tool_calls"][0]["function"];
    function["namespace"] = std::mem::replace(&mut function["name"], json!("f"));
    input["x_ck"]["original_protocol"] = json!("responses");
    assert!(matches!(
        checked(&input, &InteractionsCapability),
        Err(Error::Unsupported)
    ));
}

#[test]
fn a_result_that_states_its_own_name_repeats_none() {
    let mut input = named_once(32);
    for message in &mut input["messages"].as_array_mut().unwrap()[2..] {
        message["name"] = json!("own");
    }
    checked(&input, &InteractionsCapability).unwrap();
}

#[test]
fn redacted_blocks_check_their_replay_positions_in_one_pass() {
    use crate::codec::document::CHILD_STEPS;
    let mut messages = Vec::new();
    let mut entries = Vec::new();
    for i in 0..128 {
        let mut parts = Vec::new();
        for j in 0..2 {
            parts.push(json!({"type":"redacted","data":"hidden","replay_index":entries.len()}));
            entries.push(json!({"kind":"redacted","message_index":i,"block_index":j,"source":"chat"}));
        }
        messages.push(json!({"role":"assistant","content":parts}));
    }
    let mut input = request("chat", messages);
    input["x_ck"]["replay"] = Value::Array(entries);
    with_document(&input, |mut doc, owner| {
        let media = Registry::new(owner)?;
        let replay = doc.required(doc.required(doc.root(), "x_ck")?, "replay")?;
        let entry = doc.children(replay)?.last().unwrap();
        CHILD_STEPS.set(0);
        request_schema::validate(&doc, &media)?;
        assert!(CHILD_STEPS.get() < 256 * 100, "{}", CHILD_STEPS.get());
        doc.set(entry, "block_index", crate::codec::document::Value::Unsigned(0))?;
        assert!(matches!(request_schema::validate(&doc, &media), Err(Error::Schema)));
        Ok(())
    })
    .unwrap();
}
