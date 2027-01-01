//! Answers that a provider streams in very many small pieces, through its real ingress to every
//! client.

use super::*;

/// How many pieces the answers below come in.
const PIECES: usize = 640;

/// Pieces of a text, with characters that JSON escapes and one of two bytes.
fn pieces() -> impl Iterator<Item = String> {
    (0..PIECES).map(|n| format!("{n} \"é\"\n"))
}

/// The [`pieces`], or for a `tool` the pieces of a JSON object that holds their text.
fn arguments(tool: bool) -> Vec<String> {
    if !tool {
        return pieces().collect();
    }
    let escaped = pieces().map(|piece| {
        let quoted = json!(piece).to_string();
        quoted[1..quoted.len() - 1].to_owned()
    });
    let (open, close) = (r#"{"value":""#.to_owned(), r#""}"#.to_owned());
    [open].into_iter().chain(escaped).chain([close]).collect()
}

/// The events of an answer of `upstream` whose text, or whose one `tool` call's arguments, come in
/// [`PIECES`], as the provider sends them.
fn events(upstream: Upstream, tool: bool) -> Vec<String> {
    let pieces = arguments(tool);
    let data: Vec<Value> = match upstream {
        Upstream::Chat => chat_events(&pieces, tool),
        Upstream::Anthropic => anthropic_events(&pieces, tool),
        Upstream::Gemini => gemini_events(&pieces),
        Upstream::Responses => responses_events(&pieces, tool),
        Upstream::Interactions => unreachable!("not in the table"),
    };
    let event = |data: Value| match data["type"].as_str() {
        Some(name) => format!("event: {name}\ndata: {data}\n\n"),
        None => format!("data: {data}\n\n"),
    };
    let done = matches!(upstream, Upstream::Chat).then(|| "data: [DONE]\n\n".to_owned());
    data.into_iter().map(event).chain(done).collect()
}

/// Every chunk has its own time and an empty list of logprobs, and reports the usage so far, the last
/// one [`PIECES`] tokens.
fn chat_events(pieces: &[String], tool: bool) -> Vec<Value> {
    let first = if tool {
        json!({"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"c","type":"function",
            "function":{"name":"f","arguments":""}}]})
    } else {
        json!({"role":"assistant","content":""})
    };
    let delta = |piece: &String| match tool {
        true => json!({"tool_calls":[{"index":0,"function":{"arguments":piece}}]}),
        false => json!({"content":piece}),
    };
    let finish = if tool { "tool_calls" } else { "stop" };
    let deltas = [first].into_iter().chain(pieces.iter().map(delta));
    deltas
        .map(|delta| (delta, Value::Null))
        .chain([(json!({}), json!(finish))])
        .enumerate()
        .map(|(created, (delta, finish))| {
            let n = created.min(PIECES);
            json!({"id":"r","object":"chat.completion.chunk","created":created,"model":"m",
                "choices":[{"index":0,"delta":delta,"logprobs":{"content":[]},"finish_reason":finish}],
                "usage":{"prompt_tokens":1,"completion_tokens":n,"total_tokens":n + 1}})
        })
        .collect()
}

fn anthropic_events(pieces: &[String], tool: bool) -> Vec<Value> {
    let (block, stop) = if tool {
        (json!({"type":"tool_use","id":"c","name":"f","input":{}}), "tool_use")
    } else {
        (json!({"type":"text","text":""}), "end_turn")
    };
    let delta = |piece: &String| {
        let delta = match tool {
            true => json!({"type":"input_json_delta","partial_json":piece}),
            false => json!({"type":"text_delta","text":piece}),
        };
        json!({"type":"content_block_delta","index":0,"delta":delta})
    };
    let message = json!({"id":"r","type":"message","role":"assistant","model":"m","content":[],
        "stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}});
    let start = [
        json!({"type":"message_start","message":message}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
    ];
    let end = [
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},
            "usage":{"output_tokens":PIECES}}),
        json!({"type":"message_stop"}),
    ];
    start.into_iter().chain(pieces.iter().map(delta)).chain(end).collect()
}

/// Every record has empty grounding and reports the usage so far, the last one [`PIECES`] tokens. A call comes whole, so
/// only text comes in pieces.
fn gemini_events(pieces: &[String]) -> Vec<Value> {
    let texts = pieces.iter().map(String::as_str).chain([""]).enumerate();
    texts
        .map(|(n, text)| {
            let mut candidate = json!({"content":{"role":"model","parts":[{"text":text}]},"index":0,
                "groundingMetadata":{}});
            if n == pieces.len() {
                candidate["finishReason"] = json!("STOP");
            }
            json!({"candidates":[candidate],"modelVersion":"m","responseId":"r","usageMetadata":
                {"promptTokenCount":1,"candidatesTokenCount":n,"totalTokenCount":n + 1}})
        })
        .collect()
}

/// Every event has its `sequence_number`.
fn responses_events(pieces: &[String], tool: bool) -> Vec<Value> {
    let whole = pieces.concat();
    let item = |status: &str, text: &str, content: Value| match tool {
        true => json!({"id":"i","type":"function_call","status":status,"call_id":"c","name":"f","arguments":text}),
        false => json!({"id":"i","type":"message","status":status,"role":"assistant","content":content}),
    };
    let part = |text: &str| json!({"type":"output_text","annotations":[],"logprobs":[],"text":text});
    let of_part = |mut event: Value| {
        event["item_id"] = json!("i");
        event["output_index"] = json!(0);
        if !tool {
            event["content_index"] = json!(0);
        }
        event
    };
    let response = |status: &str, output: Value, usage: Value| json!({"id":"r","object":"response","created_at":1,"model":"m","status":status,"output":output,"usage":usage});
    let delta = |piece: &String| match tool {
        true => json!({"type":"response.function_call_arguments.delta","delta":piece}),
        false => json!({"type":"response.output_text.delta","delta":piece,"logprobs":[]}),
    };
    let mut events = vec![
        json!({"type":"response.created","response":response("in_progress", json!([]), Value::Null)}),
        json!({"type":"response.output_item.added","output_index":0,"item":item("in_progress", "", json!([]))}),
    ];
    if !tool {
        events.push(of_part(json!({"type":"response.content_part.added","part":part("")})));
    }
    events.extend(pieces.iter().map(|piece| of_part(delta(piece))));
    if tool {
        events.push(of_part(
            json!({"type":"response.function_call_arguments.done","arguments":whole}),
        ));
    } else {
        events.push(of_part(
            json!({"type":"response.output_text.done","text":whole,"logprobs":[]}),
        ));
        events.push(of_part(
            json!({"type":"response.content_part.done","part":part(&whole)}),
        ));
    }
    let done = item("completed", &whole, json!([part(&whole)]));
    let usage = json!({"input_tokens":1,"output_tokens":PIECES,"total_tokens":PIECES + 1});
    events.extend([
        json!({"type":"response.output_item.done","output_index":0,"item":done}),
        json!({"type":"response.completed","response":response("completed", json!([done]), usage)}),
    ]);
    for (sequence, event) in events.iter_mut().enumerate() {
        event["sequence_number"] = json!(sequence);
    }
    events
}

/// The text of `body`, a whole answer to `client`, or the arguments of its one `tool` call.
fn answer(client: Client, tool: bool, body: &Value) -> String {
    if !tool {
        return shown(client, Field::Text, body).concat();
    }
    let pointer = match client {
        Client::Chat => "/choices/0/message/tool_calls/0/function/arguments",
        Client::Anthropic => "/content/0/input/value",
        Client::Gemini => "/candidates/0/content/parts/0/functionCall/args/value",
        Client::Responses => "/output/0/arguments",
    };
    body.pointer(pointer).and_then(Value::as_str).unwrap().to_owned()
}

/// Every client's whole answer of `upstream`, and the event that repeats the whole answer at the
/// end of a stream to a Responses client. Released records leave room for the text but
/// not for a frame per piece, so keeping the individual records exhausts the pool.
fn check_pieces(upstream: Upstream) {
    let whole = CLIENTS.map(|client| (client, BodyMode::Buffered));
    for tool in [false, true] {
        let events = events(upstream, tool);
        for (client, mode) in whole.into_iter().chain([(Client::Responses, BodyMode::Streaming)]) {
            // A Gemini call comes whole, and a Gemini client gets each part of a Gemini text as
            // a part of its own, which costs what a part costs.
            if matches!(upstream, Upstream::Gemini) && (tool || client == Client::Gemini) {
                continue;
            }
            let streams = Streams::with_limits(96, 512 << 10);
            let mut writer = streams.request();
            let mut reader = streams.reader(writer.id());
            let mut ingress = ingress(&streams, &mut writer, upstream, BodyMode::Streaming);
            let mut events = events.iter();
            let (mut read, mut finished) = (None, false);
            let records = delivered(&mut writer, client, mode, &mut |writer| {
                if let Some(end) = read.take() {
                    writer.release_before(end).unwrap();
                }
                loop {
                    if let Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
                        read = Some(lease.record().end);
                        return Some(lease);
                    }
                    if finished {
                        return None;
                    }
                    match events.next() {
                        Some(event) => ingress.advance(writer, event.as_bytes()).unwrap(),
                        None => {
                            ingress.finish(writer).unwrap();
                            finished = true;
                        }
                    }
                }
            });
            let last = records.last().unwrap();
            let body = last.get("response").unwrap_or(last);
            let raw = tool && matches!(client, Client::Chat | Client::Responses);
            let (text, expected) = (answer(client, tool, body), arguments(raw).concat());
            // Not `assert_eq!`: a failure would print the whole text.
            let case = format!("{upstream:?} to {client:?}, {mode:?}, tool {tool}");
            assert!(text == expected, "{case}: {} bytes", text.len());
            let count = match client {
                Client::Chat => "/usage/completion_tokens",
                Client::Anthropic | Client::Responses => "/usage/output_tokens",
                Client::Gemini => "/usageMetadata/candidatesTokenCount",
            };
            assert_eq!(body.pointer(count), Some(&json!(PIECES)), "{case}: the last usage");
            if matches!((upstream, client), (Upstream::Chat, Client::Chat)) {
                assert!(body["created"].as_u64() > Some(PIECES as u64), "{case}: the last time");
            }
        }
    }
}

#[test]
fn a_chat_answer_holds_its_bytes_and_not_its_pieces() {
    check_pieces(Upstream::Chat);
}

#[test]
fn an_anthropic_answer_holds_its_bytes_and_not_its_pieces() {
    check_pieces(Upstream::Anthropic);
}

#[test]
fn a_gemini_answer_holds_its_bytes_and_not_its_pieces() {
    check_pieces(Upstream::Gemini);
}

#[test]
fn a_responses_answer_holds_its_bytes_and_not_its_pieces() {
    check_pieces(Upstream::Responses);
}

/// A Gemini client gets the parts of a Gemini answer as they came, and a short part does not hold
/// a frame: there are more parts here than frames.
#[test]
fn a_whole_gemini_answer_of_many_short_parts_keeps_them_apart() {
    let texts: Vec<String> = pieces().take(500).collect();
    let parts: Vec<Value> = texts.iter().map(|text| json!({"text":text})).collect();
    let input = json!({"responseId":"r","modelVersion":"m","candidates":[{"index":0,
        "content":{"role":"model","parts":parts},"finishReason":"STOP"}]});
    let streams = Streams::new();
    let mut writer = streams.request();
    publish(&streams, &mut writer, Upstream::Gemini, &input.to_string(), 4096);
    let records = received(&streams, &mut writer, Client::Gemini, BodyMode::Buffered);
    assert_eq!(shown(Client::Gemini, Field::Text, &records[0]), texts);
}
