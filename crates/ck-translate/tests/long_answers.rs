//! The text of a whole upstream answer, short or long, reaches every client exactly once,
//! whatever the two protocols, the client's mode and the size of the network reads.

#[path = "long_answers/pieces.rs"]
mod pieces;
#[path = "support/mod.rs"]
mod support;

use ck_provider::codec::{
    self, BodyMode, Operation, ResponseEgress, ResponseIngress, anthropic, chat, event::Direction, gemini,
    interactions, responses,
};
use ck_stream::{Lease, Read, ScratchLease, Writer};
use serde_json::{Value, json};
use std::task::Poll;
use support::{Streams, identity, responses_egress};

const LIMIT: u64 = 16 << 20;
/// The answer beside a long reasoning.
const ANSWER: &str = "ok";

#[derive(Clone, Copy, Debug)]
enum Upstream {
    Chat,
    Anthropic,
    Gemini,
    Responses,
    Interactions,
}

const UPSTREAMS: [Upstream; 5] = [
    Upstream::Chat,
    Upstream::Anthropic,
    Upstream::Gemini,
    Upstream::Responses,
    Upstream::Interactions,
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Client {
    Chat,
    Anthropic,
    Gemini,
    Responses,
}

const CLIENTS: [Client; 4] = [Client::Chat, Client::Anthropic, Client::Gemini, Client::Responses];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Text,
    Reasoning,
    Refusal,
}

/// At least `bytes` of text without a repeated line, with characters that JSON escapes and
/// characters of two to four bytes.
fn long_text(bytes: usize) -> String {
    let mut text = String::new();
    while text.len() < bytes {
        let line = format!("{} \"quoted\" back\\slash\ttab é 中文 🚀 🎉 \u{1}\n", text.len());
        text.push_str(&line);
    }
    text
}

/// The whole answer of `upstream` with `long` in `field`, or None when the protocol has no
/// place for it. Some characters are spelled as an escaped surrogate pair.
fn body(upstream: Upstream, field: Field, long: &str) -> Option<String> {
    if field == Field::Refusal && !matches!(upstream, Upstream::Chat | Upstream::Responses) {
        return None;
    }
    let list = |reasoning: Value, text: Value| match field {
        Field::Reasoning => json!([reasoning, text]),
        _ => json!([text]),
    };
    let text = if field == Field::Reasoning { ANSWER } else { long };
    let body = match upstream {
        Upstream::Chat => {
            let message = match field {
                Field::Text => json!({"role":"assistant","content":long}),
                Field::Reasoning => json!({"role":"assistant","reasoning_content":long,"content":ANSWER}),
                Field::Refusal => json!({"role":"assistant","content":null,"refusal":long}),
            };
            json!({"id":"r","object":"chat.completion","model":"m","created":1,
                "choices":[{"index":0,"message":message,"finish_reason":"stop"}]})
        }
        Upstream::Anthropic => {
            let thinking = json!({"type":"thinking","thinking":long,"signature":"sig"});
            json!({"id":"r","type":"message","role":"assistant","model":"m",
                "content":list(thinking, json!({"type":"text","text":text})),
                "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}})
        }
        Upstream::Gemini => {
            let parts = list(json!({"text":long,"thought":true}), json!({"text":text}));
            json!({"responseId":"r","modelVersion":"m","candidates":[{"index":0,
                "content":{"role":"model","parts":parts},"finishReason":"STOP"}]})
        }
        Upstream::Responses => {
            let part = match field {
                Field::Refusal => json!({"type":"refusal","refusal":long}),
                _ => json!({"type":"output_text","text":text,"annotations":[]}),
            };
            let reasoning = json!({"id":"rs","type":"reasoning","summary":[{"type":"summary_text","text":long}]});
            let message = json!({"id":"i","type":"message","role":"assistant",
                "status":"completed","content":[part]});
            json!({"id":"r","object":"response","model":"m","created_at":1,"status":"completed",
                "output":list(reasoning, message)})
        }
        Upstream::Interactions => {
            let step = |kind: &str, text: &str| json!({"type":kind,"content":[{"type":"text","text":text}]});
            json!({"id":"r","object":"interaction","status":"completed","model":"m",
                "steps":list(step("thought", long), step("model_output", text))})
        }
    };
    Some(body.to_string().replace('🎉', "\\ud83c\\udf89"))
}

/// The ingress of a response of `upstream`.
fn ingress(streams: &Streams, writer: &mut Writer, upstream: Upstream, mode: BodyMode) -> Box<dyn ResponseIngress> {
    let (identity, operation) = (identity(Direction::Response), Operation::Generate);
    match upstream {
        Upstream::Chat => {
            let ingress = chat::response::Ingress::new(writer, &streams.store, identity, operation, mode, LIMIT);
            Box::new(ingress.unwrap())
        }
        Upstream::Anthropic => {
            Box::new(anthropic::response::Ingress::new(writer, identity, operation, mode, LIMIT).unwrap())
        }
        Upstream::Gemini => Box::new(gemini::response::Ingress::new(writer, identity, operation, mode, LIMIT).unwrap()),
        Upstream::Responses => {
            Box::new(responses::response::Ingress::new(writer, identity, operation, mode, LIMIT).unwrap())
        }
        Upstream::Interactions => {
            Box::new(interactions::response::Ingress::new(writer, identity, operation, mode, LIMIT).unwrap())
        }
    }
}

/// Publishes the whole answer `input` in reads of `read` bytes.
fn publish(streams: &Streams, writer: &mut Writer, upstream: Upstream, input: &str, read: usize) {
    let mut ingress = ingress(streams, writer, upstream, BodyMode::Buffered);
    for bytes in input.as_bytes().chunks(read) {
        ingress.advance(writer, bytes).unwrap();
    }
    ingress.finish(writer).unwrap();
}

/// Appends the bytes of `part`, a piece of an egress's output, to `output`.
fn copy(part: &ScratchLease, output: &mut Vec<u8>) -> codec::Result<()> {
    let mut taken = 0;
    while taken < part.len() {
        let chunk = part.chunk(taken)?;
        output.extend_from_slice(chunk);
        taken += chunk.len();
    }
    Ok(())
}

/// The JSON values `client` receives of the published answer: the whole body, or the data of
/// each event.
fn received(streams: &Streams, writer: &mut Writer, client: Client, mode: BodyMode) -> Vec<Value> {
    let mut reader = streams.reader(writer.id());
    delivered(writer, client, mode, &mut |_| match reader.try_next() {
        Poll::Ready(Some(Read::Record(lease))) => Some(lease),
        _ => None,
    })
}

/// [`received`], of the records that `next` hands over one by one.
fn delivered(
    writer: &mut Writer,
    client: Client,
    mode: BodyMode,
    next: &mut dyn FnMut(&mut Writer) -> Option<Lease>,
) -> Vec<Value> {
    fn drain(
        mut egress: impl ResponseEgress,
        writer: &mut Writer,
        next: &mut dyn FnMut(&mut Writer) -> Option<Lease>,
    ) -> String {
        let mut output = Vec::new();
        while let Some(lease) = next(writer) {
            egress.advance(writer, lease, |part| copy(&part, &mut output)).unwrap();
        }
        egress.finish().unwrap();
        String::from_utf8(output).unwrap()
    }
    let (identity, operation) = (identity(Direction::Response), Operation::Generate);
    let output = match client {
        Client::Chat => {
            let egress = ck_translate::chat::egress::Egress::new(writer, identity, operation, mode, true, |_| {});
            drain(egress.unwrap(), writer, next)
        }
        Client::Anthropic => {
            let egress = ck_translate::anthropic::egress::Egress::new(writer, identity, operation, mode, |_| {});
            drain(egress.unwrap(), writer, next)
        }
        Client::Gemini => {
            let egress = ck_translate::gemini::egress::Egress::new(writer, identity, operation, mode, |_| {});
            drain(egress.unwrap(), writer, next)
        }
        Client::Responses => {
            let egress = responses_egress(writer, operation, mode);
            drain(egress.unwrap(), writer, next)
        }
    };
    if mode == BodyMode::Buffered {
        return vec![serde_json::from_str(&output).unwrap()];
    }
    output
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

fn elements(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// The pieces of `field` that `record`, a whole body or one event's data, shows a client.
fn shown(client: Client, field: Field, record: &Value) -> Vec<&str> {
    match client {
        Client::Chat => {
            let choice = &record["choices"][0];
            let message = choice.get("message").unwrap_or(&choice["delta"]);
            let name = match field {
                Field::Text => "content",
                Field::Reasoning => "reasoning_content",
                Field::Refusal => "refusal",
            };
            message[name].as_str().into_iter().collect()
        }
        // A refusal is ordinary text to Anthropic and Gemini clients.
        Client::Anthropic => {
            let name = if field == Field::Reasoning { "thinking" } else { "text" };
            elements(&record["content"])
                .chain([&record["content_block"], &record["delta"]])
                .filter_map(|block| block[name].as_str())
                .collect()
        }
        Client::Gemini => elements(&record["candidates"][0]["content"]["parts"])
            .filter(|part| (part["thought"] == true) == (field == Field::Reasoning))
            .filter_map(|part| part["text"].as_str())
            .collect(),
        Client::Responses => {
            let (kinds, name): (&[&str], _) = match field {
                Field::Text => (&["output_text"], "text"),
                Field::Reasoning => (&["reasoning_text", "summary_text"], "text"),
                Field::Refusal => (&["refusal"], "refusal"),
            };
            let event = record["type"].as_str().unwrap_or_default();
            if let Some(event) = event.strip_suffix(".delta") {
                let ours = kinds.iter().any(|kind| event.ends_with(kind));
                return record["delta"].as_str().filter(|_| ours).into_iter().collect();
            }
            elements(&record["output"])
                .flat_map(|item| elements(&item["summary"]).chain(elements(&item["content"])))
                .filter(|part| kinds.iter().any(|kind| part["type"] == *kind))
                .filter_map(|part| part[name].as_str())
                .collect()
        }
    }
}

/// Asserts that `client` gets exactly `expected` in `field` of the published answer, in both
/// modes, and again in the full response that ends a Responses event stream.
fn assert_received(streams: &Streams, writer: &mut Writer, client: Client, expected: &[(Field, &str)], case: &str) {
    for mode in [BodyMode::Buffered, BodyMode::Streaming] {
        let records = received(streams, writer, client, mode);
        for &(field, expected) in expected {
            let at = format!("{case} to {client:?}, {mode:?} {field:?}");
            let pieces = records.iter().flat_map(|record| shown(client, field, record));
            let text: String = pieces.collect();
            // Not `assert_eq!`: a failure would print the whole text.
            assert!(text == expected, "{at}: {} bytes", text.len());
            if client == Client::Responses && mode == BodyMode::Streaming {
                let last = records.last().unwrap();
                assert_eq!(last["type"], "response.completed", "{at}");
                let text = shown(client, field, &last["response"]).concat();
                assert!(text == expected, "{at} at completion: {} bytes", text.len());
            }
        }
    }
}

/// Every upstream that has a place for `field`, every size and both read sizes, to every client.
fn check(field: Field) {
    for bytes in [16, 2048, 100_000] {
        let long = long_text(bytes);
        for upstream in UPSTREAMS {
            let Some(input) = body(upstream, field, &long) else {
                continue;
            };
            for read in [13, 4096] {
                let streams = Streams::new();
                let mut writer = streams.request();
                publish(&streams, &mut writer, upstream, &input, read);
                let case = format!("{upstream:?} {bytes} bytes in reads of {read}");
                for client in CLIENTS {
                    let mut expected = vec![(field, long.as_str())];
                    if field == Field::Reasoning {
                        expected.push((Field::Text, ANSWER));
                    }
                    assert_received(&streams, &mut writer, client, &expected, &case);
                }
            }
        }
    }
}

#[test]
fn text_of_a_whole_answer_reaches_every_client_once() {
    check(Field::Text);
}

#[test]
fn reasoning_of_a_whole_answer_reaches_every_client_once() {
    check(Field::Reasoning);
}

#[test]
fn refusal_of_a_whole_answer_reaches_every_client_once() {
    check(Field::Refusal);
}

/// Every read here ends the held text early, often inside a character or an escape, which then
/// waits for the read that completes it.
#[test]
fn a_flush_between_two_reads_of_a_whole_chat_answer_splits_no_character() {
    let long = long_text(4096);
    let input = body(Upstream::Chat, Field::Text, &long).unwrap();
    let streams = Streams::new();
    let mut writer = streams.request();
    let (identity, operation, mode) = (identity(Direction::Response), Operation::Generate, BodyMode::Buffered);
    let ingress = chat::response::Ingress::new(&mut writer, &streams.store, identity, operation, mode, LIMIT);
    let mut ingress = ingress.unwrap();
    for bytes in input.as_bytes().chunks(13) {
        ingress.advance(&mut writer, bytes).unwrap();
        ingress.flush(&mut writer).unwrap();
    }
    ingress.finish(&mut writer).unwrap();
    for client in CLIENTS {
        assert_received(
            &streams,
            &mut writer,
            client,
            &[(Field::Text, long.as_str())],
            "flushed",
        );
    }
}

fn assert_bounded_records(streams: &Streams, writer: &Writer, case: &str) {
    let largest = streams.published(writer.id()).records.iter().map(Vec::len).max();
    assert!(largest.unwrap() < 64 * 1024, "{case}: {largest:?} bytes");
}

/// A choice that names its `index` after the message is published only when the body ends, in
/// records as small as those of text published while it arrives.
#[test]
fn a_long_chat_answer_before_its_index_is_published_in_bounded_records() {
    let long = long_text(100_000);
    let details = json!([{"type":"reasoning.text","text":long}]);
    for (name, value, field) in [
        ("content", json!(long), Field::Text),
        ("refusal", json!(long), Field::Refusal),
        ("reasoning_content", json!(long), Field::Reasoning),
        ("reasoning", json!(long), Field::Reasoning),
        ("reasoning_details", details, Field::Reasoning),
    ] {
        let message = json!({"role":"assistant",name:value});
        let input = json!({"id":"r","model":"m","created":1,
            "choices":[{"message":message,"finish_reason":"stop","index":0}]});
        let input = input.to_string().replace('🎉', "\\ud83c\\udf89");
        assert!(input.find("\"index\"") > input.find("\"message\""));
        let streams = Streams::new();
        let mut writer = streams.request();
        publish(&streams, &mut writer, Upstream::Chat, &input, 4096);
        assert_bounded_records(&streams, &writer, name);
        for client in CLIENTS {
            assert_received(&streams, &mut writer, client, &[(field, long.as_str())], name);
        }
    }
}

/// A whole Chat answer spans many records without reaching the record size bound.
#[test]
fn a_large_chat_answer_is_published_in_bounded_records() {
    let long = long_text(768 << 10);
    let input = body(Upstream::Chat, Field::Text, &long).unwrap();
    let streams = Streams::with_all_limits(512, 4 << 20, 2 << 20);
    let mut writer = streams.request();
    publish(&streams, &mut writer, Upstream::Chat, &input, 65_536);
    assert_bounded_records(&streams, &writer, "768 KiB");
    for client in CLIENTS {
        assert_received(
            &streams,
            &mut writer,
            client,
            &[(Field::Text, long.as_str())],
            "768 KiB",
        );
    }
}
