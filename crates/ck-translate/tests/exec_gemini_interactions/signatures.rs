//! Two turns against an Interactions upstream: the client replays the first answer, and the
//! second request holds the thought and call steps of that answer with their signatures.

use super::*;

// Protobuf field 2 holding field 1, whose bytes start with 1: the form of a Gemini thought signature.
const A: &str = "EgMKAQE=";
const B: &str = "EgQKAgEC";
const C: &str = "EgQKAgED";

/// A signed thought with a text, a signed call, a signature alone and the second, parallel call.
fn whole() -> Reply {
    let body = json!({"id":"int_1","model":"gemini-3-pro-preview","status":"completed","steps":[
        {"type":"thought","signature":A,"summary":[{"type":"text","text":"plan"}]},
        {"type":"function_call","id":"c1","name":"lookup","arguments":{},"signature":B},
        {"type":"thought","signature":C},
        {"type":"function_call","id":"c2","name":"lookup","arguments":{}}
    ],"usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}});
    Reply::json(body.to_string())
}

/// A streamed answer of the step `events`.
fn completed(mut events: Vec<Value>) -> Reply {
    events.push(
        json!({"event_type":"interaction.completed","interaction":{"id":"int_1","status":"completed",
        "usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}}}),
    );
    let sse: String = events.iter().map(|event| format!("data: {event}\n\n")).collect();
    Reply::sse(sse)
}

/// The answer of [`whole`], streamed.
fn streamed() -> Reply {
    let start = |index: u64, step: Value| json!({"event_type":"step.start","index":index,"step":step});
    let delta = |index: u64, delta: Value| json!({"event_type":"step.delta","index":index,"delta":delta});
    let stop = |index: u64| json!({"event_type":"step.stop","index":index});
    let arguments = || json!({"type":"arguments_delta","arguments":"{}"});
    completed(vec![
        start(0, json!({"type":"thought"})),
        delta(
            0,
            json!({"type":"thought_summary","content":{"type":"text","text":"plan"}}),
        ),
        delta(0, json!({"type":"thought_signature","signature":A})),
        stop(0),
        start(
            1,
            json!({"type":"function_call","id":"c1","name":"lookup","signature":B}),
        ),
        delta(1, arguments()),
        stop(1),
        start(2, json!({"type":"thought","signature":C})),
        stop(2),
        start(3, json!({"type":"function_call","id":"c2","name":"lookup"})),
        delta(3, arguments()),
        stop(3),
    ])
}

/// One turn of a `protocol` client: the upstream request, and the JSON values the client got.
/// The upstream always streams for a Gemini client.
async fn turn(protocol: &str, stream: bool, request: &Value) -> (Value, Vec<Value>) {
    let reply = if stream || protocol == "gemini" {
        streamed()
    } else {
        whole()
    };
    exchanged(reply, protocol, stream, request).await
}

/// [`turn`] against an upstream that answers with `reply`.
async fn exchanged(reply: Reply, protocol: &str, stream: bool, request: &Value) -> (Value, Vec<Value>) {
    let upstream = StreamUpstream::start([reply]).await;
    let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/responses");
    let body = serde_json::to_vec(request).unwrap();
    let output = exchange_run(&exchange, protocol, Operation::Generate, stream, &body)
        .await
        .unwrap();
    (upload(&upstream.captured()), values(&output))
}

/// The thought and call steps of an upstream request.
fn steps(upload: &Value) -> Value {
    let input = upload["input"].as_array().unwrap();
    let kept = |step: &&Value| step["type"] == "thought" || step["type"] == "function_call";
    Value::Array(input.iter().filter(kept).cloned().collect())
}

/// The steps of the answer as a request states them: a call's signature is the thought step
/// ahead of it.
fn answer() -> Value {
    json!([
        {"type":"thought","signature":A,"content":[{"type":"text","text":"plan"}]},
        {"type":"thought","signature":B},
        {"type":"function_call","name":"lookup","arguments":{},"id":"c1"},
        {"type":"thought","signature":C},
        {"type":"function_call","name":"lookup","arguments":{},"id":"c2"}
    ])
}

#[tokio::test]
async fn a_responses_client_replays_every_signature() {
    for stream in [false, true] {
        let request = |input: Value| json!({"model":"gemini-3-pro-preview","stream":stream,"input":input});
        let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]});
        let (_, got) = turn("responses", stream, &request(json!([user]))).await;
        let response = got
            .iter()
            .find_map(|value| {
                if stream {
                    (value["type"] == "response.completed").then(|| &value["response"])
                } else {
                    Some(value)
                }
            })
            .unwrap();
        let output = response["output"].as_array().unwrap();
        let types: Vec<&str> = output.iter().map(|item| item["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            ["reasoning", "reasoning", "function_call", "reasoning", "function_call"]
        );
        let mut input = vec![user];
        input.extend_from_slice(output);
        for id in ["c1", "c2"] {
            input.push(json!({"type":"function_call_output","call_id":id,"output":"ok"}));
        }
        let (sent, _) = turn("responses", stream, &request(json!(input))).await;
        assert_eq!(steps(&sent), answer(), "stream: {stream}");

        // Without its signatures the history is still answered.
        for item in &mut input {
            item.as_object_mut().unwrap().remove("encrypted_content");
        }
        let (sent, _) = turn("responses", stream, &request(json!(input))).await;
        assert_eq!(
            steps(&sent),
            json!([
                {"type":"thought","content":[{"type":"text","text":"plan"}]},
                {"type":"function_call","name":"lookup","arguments":{},"id":"c1"},
                {"type":"function_call","name":"lookup","arguments":{},"id":"c2"}
            ]),
            "stream: {stream}"
        );
    }
}

#[tokio::test]
async fn a_gemini_client_replays_every_signature() {
    for stream in [false, true] {
        let user = json!({"role":"user","parts":[{"text":"go"}]});
        let (_, got) = turn("gemini", stream, &json!({"contents":[user]})).await;
        let parts: Vec<Value> = got
            .iter()
            .filter_map(|value| value["candidates"][0]["content"]["parts"].as_array())
            .flatten()
            .cloned()
            .collect();
        let result = |id: &str| json!({"functionResponse":{"id":id,"name":"lookup","response":{"result":"ok"}}});
        let request = json!({"contents":[
            user,
            {"role":"model","parts":parts},
            {"role":"user","parts":[result("c1"), result("c2")]}
        ]});
        let (sent, _) = turn("gemini", stream, &request).await;
        assert_eq!(steps(&sent), answer(), "stream: {stream}");
    }
}

/// The first request of a Responses client.
fn first_turn(stream: bool) -> Value {
    json!({"model":"gemini-3-pro-preview","stream":stream,"input":"go"})
}

/// The output items `request` gets for `reply`.
async fn output(reply: Reply, request: &Value) -> Vec<Value> {
    let stream = request["stream"] == true;
    let (_, got) = exchanged(reply, "responses", stream, request).await;
    let response = match stream {
        true => &got.iter().find(|value| value["type"] == "response.completed").unwrap()["response"],
        false => &got[0],
    };
    response["output"].as_array().unwrap().clone()
}

fn types(output: &[Value]) -> Vec<&str> {
    output.iter().map(|item| item["type"].as_str().unwrap()).collect()
}

/// The steps the upstream gets when the client of `request` replays `output` and answers its calls.
async fn second_turn(mut request: Value, output: &[Value]) -> Value {
    let results = output.iter().filter(|item| item["call_id"].is_string()).map(|call| {
        let kind = format!("{}_output", call["type"].as_str().unwrap());
        json!({"type":kind,"call_id":call["call_id"],"output":"ok"})
    });
    request["input"] = output.iter().cloned().chain(results).collect();
    let (sent, _) = turn("responses", true, &request).await;
    steps(&sent)
}

/// A call's signature may come as a delta behind its arguments, when the client already has the
/// call; a replay states it ahead of that call all the same.
#[tokio::test]
async fn a_signature_behind_the_arguments_returns_ahead_of_its_call() {
    let mut events = Vec::new();
    for (index, id, signature) in [(0, "c1", A), (1, "c2", B)] {
        events.extend([
            json!({"event_type":"step.start","index":index,"step":{"type":"function_call","id":id,"name":"lookup"}}),
            json!({"event_type":"step.delta","index":index,"delta":{"type":"arguments_delta","arguments":"{}"}}),
            json!({"event_type":"step.delta","index":index,"delta":{"type":"thought_signature","signature":signature}}),
            json!({"event_type":"step.stop","index":index}),
        ]);
    }
    let output = output(completed(events), &first_turn(true)).await;
    assert_eq!(
        types(&output),
        ["function_call", "reasoning", "function_call", "reasoning"]
    );
    assert_eq!(
        second_turn(first_turn(true), &output).await,
        json!([
            {"type":"thought","signature":A},
            {"type":"function_call","name":"lookup","arguments":{},"id":"c1"},
            {"type":"thought","signature":B},
            {"type":"function_call","name":"lookup","arguments":{},"id":"c2"}
        ])
    );
}

/// An upstream may state a call's signature at its start and again in deltas, or only in several
/// equal deltas. A Gemini client joins what one call gets, as stored history does.
#[tokio::test]
async fn a_repeated_signature_is_one_item() {
    for (at_start, items) in [
        (true, ["reasoning", "function_call"]),
        (false, ["function_call", "reasoning"]),
    ] {
        let mut step = json!({"type":"function_call","id":"c1","name":"lookup"});
        if at_start {
            step["signature"] = A.into();
        }
        let repeated = json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":A}});
        let events = vec![
            json!({"event_type":"step.start","index":0,"step":step}),
            json!({"event_type":"step.delta","index":0,"delta":{"type":"arguments_delta","arguments":"{}"}}),
            repeated.clone(),
            repeated,
            json!({"event_type":"step.stop","index":0}),
        ];
        let request = json!({"contents":[{"role":"user","parts":[{"text":"go"}]}]});
        let (_, got) = exchanged(completed(events.clone()), "gemini", true, &request).await;
        let signatures: Vec<&Value> = got
            .iter()
            .filter_map(|value| value["candidates"][0]["content"]["parts"].as_array())
            .flatten()
            .filter_map(|part| part.get("thoughtSignature"))
            .collect();
        assert_eq!(signatures, [A], "at start: {at_start}");

        let output = output(completed(events), &first_turn(true)).await;
        assert_eq!(types(&output), items);
        assert_eq!(
            second_turn(first_turn(true), &output).await,
            json!([
                {"type":"thought","signature":A},
                {"type":"function_call","name":"lookup","arguments":{},"id":"c1"}
            ]),
            "at start: {at_start}"
        );
    }
}

/// A client with `apply_patch` gets a call only once its name is known; the signature waits for
/// the name with the call's id and arguments.
#[tokio::test]
async fn a_signature_ahead_of_the_calls_name_is_kept() {
    let mut request = first_turn(true);
    request["tools"] = json!([
        {"type":"custom","name":"apply_patch","format":{"type":"grammar","definition":"start: patch"}}
    ]);
    let arguments = r#"{"input":"a"}"#;
    let events = vec![
        json!({"event_type":"step.start","index":0,"step":{"type":"function_call","id":"p1","signature":A}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"arguments_delta","arguments":arguments}}),
        json!({"event_type":"step.stop","index":0,"step":{"name":"apply_patch"}}),
    ];
    let output = output(completed(events), &request).await;
    assert_eq!(types(&output), ["reasoning", "custom_tool_call"]);
    assert_eq!(output[1]["input"], "a");
    assert_eq!(
        second_turn(request, &output).await,
        json!([
            {"type":"thought","signature":A},
            {"type":"function_call","name":"apply_patch","arguments":{"input":"a"},"id":"p1"}
        ])
    );
}

/// A signature signs every text of its whole thought, which stay together in one item, and a
/// `summary` too. Without one, each text of the `content` is an item and a `summary` gives none.
#[tokio::test]
async fn only_a_signed_thought_keeps_its_texts_in_one_item() {
    for (texts, signature, items) in [
        ("content", None, 2),
        ("content", Some(A), 1),
        ("summary", None, 0),
        ("summary", Some(A), 1),
    ] {
        let mut thought = json!({"type":"thought",texts:[{"type":"text","text":"a"},{"type":"text","text":"b"}]});
        if let Some(signature) = signature {
            thought["signature"] = signature.into();
        }
        let body = json!({"id":"int_1","model":"gemini-3-pro-preview","status":"completed","steps":[thought],
            "usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}});
        let output = output(Reply::json(body.to_string()), &first_turn(false)).await;
        assert_eq!(output.len(), items, "{texts} {output:?}");
        assert!(output.iter().all(|item| item["type"] == "reasoning"), "{output:?}");
    }
}
