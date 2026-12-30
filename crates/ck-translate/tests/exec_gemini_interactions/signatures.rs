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

const WEATHER: &str = "get_weather";
const PLACEHOLDER: &str = "skip_thought_signature_validator";

/// Refuse an unsigned first call in every tool turn, not unsigned siblings of that call.
async fn weather_upstream(
    axum::extract::State(parallel): axum::extract::State<bool>,
    axum::Json(body): axum::Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut first = true;
    let mut marked = false;
    let mut results = 0;
    let mut ids = std::collections::HashSet::new();
    for step in body["input"].as_array().unwrap() {
        match step["type"].as_str().unwrap() {
            "user_input" => first = true,
            "function_result" => {
                first = true;
                assert!(ids.remove(step["call_id"].as_str().unwrap()));
                results += 1;
            }
            "function_call" => {
                if first != marked {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error":{"message":"Missing or misplaced thought signature"}})),
                    )
                        .into_response();
                }
                first = false;
                assert!(ids.insert(step["id"].as_str().unwrap()));
            }
            _ => {}
        }
        marked = step["type"] == "thought" && step["signature"] == PLACEHOLDER;
    }
    assert!(ids.is_empty());
    let calls = (0..=usize::from(parallel)).map(|index| {
        json!({"type":"function_call","id":format!("call_{results}_{index}"),"name":WEATHER,
            "arguments":{"city":if index == 0 {"Paris"} else {"Rome"}},"signature":A})
    });
    let usage = json!({"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5});
    let interaction = json!({"id":"int_weather","model":"gemini-3.5-flash-lite","status":"completed","usage":usage});
    if body["stream"] == true {
        let mut sse = String::new();
        for (index, mut call) in calls.enumerate() {
            let arguments = call.as_object_mut().unwrap().remove("arguments").unwrap().to_string();
            for event in [
                json!({"event_type":"step.start","index":index,"step":call}),
                json!({"event_type":"step.delta","index":index,"delta":{"type":"arguments_delta","arguments":arguments}}),
                json!({"event_type":"step.stop","index":index}),
            ] {
                sse.push_str(&format!("data: {event}\n\n"));
            }
        }
        let done = json!({"event_type":"interaction.completed","interaction":interaction});
        sse.push_str(&format!("data: {done}\n\n"));
        ([("content-type", "text/event-stream")], sse).into_response()
    } else {
        let mut interaction = interaction;
        interaction["steps"] = calls.collect();
        axum::Json(interaction).into_response()
    }
}

fn chat_calls(output: &[Value], stream: bool) -> Vec<Value> {
    if !stream {
        return output[0]["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap()
            .clone();
    }
    let mut calls = std::collections::BTreeMap::new();
    for delta in output
        .iter()
        .flat_map(|v| v["choices"][0]["delta"]["tool_calls"].as_array().into_iter().flatten())
    {
        let index = delta["index"].as_u64().unwrap();
        let (call, args) = calls.entry(index).or_insert_with(|| (Value::Null, String::new()));
        if delta["id"].is_string() {
            *call = delta.clone();
        }
        args.push_str(delta["function"]["arguments"].as_str().unwrap_or_default());
    }
    calls
        .into_values()
        .map(|(mut call, args)| {
            call["function"]["arguments"] = args.into();
            call
        })
        .collect()
}

fn claude_calls(output: &[Value], stream: bool) -> Vec<Value> {
    if !stream {
        return output[0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .cloned()
            .collect();
    }
    let mut calls = std::collections::BTreeMap::new();
    for event in output {
        if event["content_block"]["type"] == "tool_use" {
            calls.insert(
                event["index"].as_u64().unwrap(),
                (event["content_block"].clone(), String::new()),
            );
        } else if event["delta"]["type"] == "input_json_delta" {
            let (_, args) = calls.get_mut(&event["index"].as_u64().unwrap()).unwrap();
            args.push_str(event["delta"]["partial_json"].as_str().unwrap());
        }
    }
    calls
        .into_values()
        .map(|(mut call, args)| {
            call["input"] = serde_json::from_str(&args).unwrap();
            call
        })
        .collect()
}

fn answer_weather(messages: &mut Vec<Value>, protocol: &str, calls: &[Value]) {
    if protocol == "chat" {
        messages.push(json!({"role":"assistant","tool_calls":calls}));
        messages.extend(
            calls
                .iter()
                .map(|call| json!({"role":"tool","tool_call_id":call["id"],"content":"sunny"})),
        );
    } else {
        messages.push(json!({"role":"assistant","content":calls}));
        let results: Vec<_> = calls
            .iter()
            .map(|call| json!({"type":"tool_result","tool_use_id":call["id"],"content":"sunny"}))
            .collect();
        messages.push(json!({"role":"user","content":results}));
    }
}

async fn weather_round_trip(protocol: &str, stream: bool, parallel: bool, foreign: bool) {
    let app = axum::Router::new()
        .route("/v1beta/interactions", axum::routing::post(weather_upstream))
        .with_state(parallel);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let credential = credential("gemini-interactions", &url, "fake-interactions-key");
    let route = if protocol == "chat" {
        "/v1/chat/completions"
    } else {
        "/v1/messages"
    };
    let exchange = Exchange::new(credential, "gemini-3.5-flash-lite", route);
    let mut messages = vec![json!({"role":"user","content":"How's the weather?"})];
    if foreign {
        let call = if protocol == "chat" {
            json!({"id":"call_other","type":"function","function":{"name":WEATHER,"arguments":"{\"city\":\"Paris\"}"}})
        } else {
            json!({"id":"call_other","type":"tool_use","name":WEATHER,"input":{"city":"Paris"}})
        };
        answer_weather(&mut messages, protocol, &[call]);
        messages.push(json!({"role":"user","content":"How about now?"}));
    }
    let tools = if protocol == "chat" {
        json!([{"type":"function","function":{"name":WEATHER,"parameters":{"type":"object"}}}])
    } else {
        json!([{"name":WEATHER,"input_schema":{"type":"object"}}])
    };
    for turn in 1..=if parallel { 3 } else { 2 } {
        let mut request = json!({"model":exchange.model,"stream":stream,"messages":messages,"tools":tools});
        if protocol == "anthropic" {
            request["max_tokens"] = 64.into();
        }
        let body = serde_json::to_vec(&request).unwrap();
        let output = exchange_run(&exchange, protocol, Operation::Generate, stream, &body).await;
        let output = values(&output.unwrap_or_else(|e| panic!("{protocol} stream={stream}, turn {turn}: {e}")));
        let calls = if protocol == "chat" {
            chat_calls(&output, stream)
        } else {
            claude_calls(&output, stream)
        };
        assert_eq!(calls.len(), 1 + usize::from(parallel));
        let first = &calls[0];
        let prior_results = (turn - 1) * (1 + usize::from(parallel)) + usize::from(foreign);
        assert_eq!(first["id"], format!("call_{prior_results}_0"));
        if protocol == "chat" {
            assert_eq!(first["function"]["name"], WEATHER);
            assert_eq!(
                serde_json::from_str::<Value>(first["function"]["arguments"].as_str().unwrap()).unwrap(),
                json!({"city":"Paris"})
            );
        } else {
            assert_eq!(first["name"], WEATHER);
            assert_eq!(first["input"], json!({"city":"Paris"}));
        }
        answer_weather(&mut messages, protocol, &calls);
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn weather_chat_whole() {
    weather_round_trip("chat", false, false, false).await;
}

#[tokio::test]
async fn weather_chat_streamed() {
    weather_round_trip("chat", true, false, false).await;
}

#[tokio::test]
async fn weather_claude_whole() {
    weather_round_trip("anthropic", false, false, false).await;
}

#[tokio::test]
async fn weather_claude_streamed() {
    weather_round_trip("anthropic", true, false, false).await;
}

#[tokio::test]
async fn weather_parallel_calls_across_turns_with_foreign_history() {
    weather_round_trip("chat", true, true, true).await;
    weather_round_trip("anthropic", false, true, true).await;
}

#[test]
fn a_stored_signature_keeps_its_call() {
    use ck_provider::codec::{
        ClientCapability, RequestEgress, RequestFence,
        document::Value as Node,
        interactions::request::{Egress, InteractionsCapability},
    };
    use ck_translate::chat::request::Ingress;

    let streams = Streams::new();
    let mut owner = streams.request();
    let body = br#"{"model":"m","messages":[{"role":"assistant","tool_calls":[
        {"id":"c1","type":"function","function":{"name":"lookup","arguments":"{}"}},
        {"id":"c2","type":"function","function":{"name":"lookup","arguments":"{}"}}
    ]}]}"#;
    let id = identity(Direction::Request);
    let mut ingress = Ingress::new(&mut owner, &streams.store, id, Operation::Generate, LIMIT).unwrap();
    fence(&mut ingress, &mut owner, body, body.len(), &ClientCapability).unwrap();
    let mut request = ingress.into_request().unwrap();
    let doc = &mut request.document;
    let messages = doc.required(doc.root(), "messages").unwrap();
    let message = doc.children(messages).unwrap().next().unwrap();
    let calls = doc.required(message, "tool_calls").unwrap();
    let mut calls = doc.children(calls).unwrap();
    let (first, second) = (calls.next().unwrap(), calls.next().unwrap());
    for (call, signature) in [(first, A), (second, B)] {
        let entry = doc.add(None, Node::Object).unwrap();
        doc.set(entry, "signature", Node::Text(signature)).unwrap();
        doc.bind_origin(entry, call, Some("signature")).unwrap();
    }
    let checked = RequestFence::default()
        .end(request.view(), &InteractionsCapability)
        .unwrap();
    let egress = Egress {
        model: "m",
        upstream_stream: false,
    };
    let lease = egress.encode(&checked, &mut owner).unwrap();
    let sent: Value = serde_json::from_slice(&lease_bytes(&lease)).unwrap();
    assert_eq!(
        steps(&sent),
        json!([
            {"type":"thought","signature":A},
            {"type":"function_call","name":"lookup","arguments":{},"id":"c1"},
            {"type":"thought","signature":B},
            {"type":"function_call","name":"lookup","arguments":{},"id":"c2"}
        ])
    );
}
