//! The bytes of published request records. Stored records are read back by later attempts and
//! clients, so a change to how they are written must not change them: each case pins the length
//! and hash of one document's canonical stream.
#[path = "semantic/mod.rs"]
#[allow(dead_code, reason = "these tests use only the configured store and its output")]
mod semantic;

use ck_provider::codec::{
    self, Operation, RequestIngress,
    event::{Direction, Identity, LocalId},
};
use ck_translate::{anthropic, gemini, responses, search};
use semantic::Mapped;
use serde_json::{Value, json};

fn identity() -> Identity {
    Identity {
        request_id: LocalId::new("request-0123456789abcdef").unwrap(),
        stream_id: LocalId::new("stream\"\\\n").unwrap(),
        attempt: 3,
        direction: Direction::Request,
    }
}

/// Member names that need JSON escapes or RFC 6901 escapes, deep nesting and empty values.
fn schema() -> Value {
    let mut deep = json!({"type":"string","a/b":[], "c~d":{}, "":""});
    for level in 0..24 {
        let name = ["n", "a/b", "c~d", "g\"h", "é\n", "\u{1}\\", "😀"][level % 7];
        deep = json!({"type":"object","properties":{name: deep}});
    }
    json!({"type":"object","properties":{
        "a/b":{"type":"number","default":1.5},
        "c~d":{"type":"string","default":"~/\"\\\n\r\t\u{1}é😀"},
        "~1":{"type":"object","properties":{}},
        "g\"h\\i":{"default":null},
        "\u{1}\n":{"type":"array","items":{},"enum":[]},
        "":{"type":"boolean","default":false},
        "deep": deep,
    }})
}

/// Text of about `length` bytes with escapes, so records longer than a frame cross one.
fn long(length: usize) -> String {
    "plain words \"quoted\" \\ and\nnew lines é😀 ".repeat(length / 40 + 1)
}

/// Strings of every size step, so records fall on both sides of any short-record path.
fn ladder() -> Vec<String> {
    (0..100).map(|step| "y".repeat(step * 50)).collect()
}

/// Base64 long enough to take several data records.
fn image() -> String {
    "QUJD".repeat(20_000)
}

fn anthropic_body() -> Value {
    let mut messages: Vec<Value> = ladder()
        .into_iter()
        .map(|text| json!({"role":"user","content":text}))
        .collect();
    messages.push(json!({"role":"user","content":[
        {"type":"text","text":long(40_000),"cache_control":{"type":"ephemeral"}},
        {"type":"image","source":{"type":"base64","media_type":"image/png","data":image()}},
    ]}));
    json!({"model":"m","max_tokens":8,"stop_sequences":[],"metadata":{},"messages":messages,
        "tools":[{"name":"f","input_schema":schema()}]})
}

fn chat_body() -> Value {
    let mut messages: Vec<Value> = ladder()
        .into_iter()
        .map(|text| json!({"role":"user","content":text}))
        .collect();
    messages.push(json!({"role":"user","content":[
        {"type":"text","text":long(40_000)},
        {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{}", image())}},
    ]}));
    messages.push(json!({"role":"assistant","content":null,"tool_calls":[
        {"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\":[]}"}}]}));
    messages.push(json!({"role":"tool","tool_call_id":"c","content":long(5_000)}));
    json!({"model":"m","messages":messages,"stop":[],"metadata":{},
        "tools":[{"type":"function","function":{"name":"f","parameters":schema()}}]})
}

fn responses_body() -> Value {
    let mut input: Vec<Value> = ladder()
        .into_iter()
        .map(|text| json!({"type":"message","role":"user","content":text}))
        .collect();
    input.push(json!({"type":"message","role":"user","content":[
        {"type":"input_text","text":long(40_000)},
        {"type":"input_image","image_url":format!("data:image/png;base64,{}", image())},
    ]}));
    input.push(json!({"type":"function_call","call_id":"c","name":"f","arguments":"{\"a\":[]}"}));
    input.push(json!({"type":"function_call_output","call_id":"c","output":long(5_000)}));
    json!({"model":"m","input":input,"include":[],"metadata":{},
        "tools":[{"type":"function","name":"f","parameters":schema()}]})
}

fn gemini_body() -> Value {
    let mut contents: Vec<Value> = ladder()
        .into_iter()
        .map(|text| json!({"role":"user","parts":[{"text":text}]}))
        .collect();
    contents.push(json!({"role":"user","parts":[
        {"text":long(40_000)},
        {"inlineData":{"mimeType":"image/png","data":image()}},
    ]}));
    json!({"contents":contents,"safetySettings":[],"generationConfig":{},
        "tools":[{"functionDeclarations":[{"name":"f","parametersJsonSchema":schema()}]}]})
}

/// The canonical stream `ingress` publishes for `body` fed in `chunk`-byte advances.
fn published<I: RequestIngress>(
    mapped: &mut Mapped,
    mut ingress: I,
    body: &[u8],
    chunk: usize,
    capability: &impl codec::Capability,
) -> Vec<u8> {
    for part in body.chunks(chunk) {
        ingress.advance(&mut mapped.writer, part).unwrap();
    }
    ingress.finish(&mut mapped.writer, capability).unwrap();
    mapped.output(&mapped.writer)
}

fn mapped() -> Mapped {
    Mapped::configured(std::sync::Arc::new(ck_stream::ManualClock::default()), 512)
}

fn records(protocol: &str, chunk: usize) -> Vec<u8> {
    let mut mapped = mapped();
    let (writer, store, operation, limit) = (&mut mapped.writer, &mapped.store, Operation::Generate, 4 << 20);
    match protocol {
        "anthropic" => {
            let ingress = anthropic::request::Ingress::new(writer, store, identity(), operation, limit).unwrap();
            let capability = codec::anthropic::request::AnthropicCapability::default();
            let body = anthropic_body().to_string();
            published(&mut mapped, ingress, body.as_bytes(), chunk, &capability)
        }
        "chat" => {
            let ingress =
                ck_translate::chat::request::Ingress::new(writer, store, identity(), operation, limit).unwrap();
            let body = chat_body().to_string();
            let capability = codec::chat::request::ChatCapability;
            published(&mut mapped, ingress, body.as_bytes(), chunk, &capability)
        }
        "responses" => {
            let ingress = responses::request::Ingress::new(writer, store, identity(), operation, limit).unwrap();
            let body = responses_body().to_string();
            let capability = codec::responses::request::ResponsesCapability;
            published(&mut mapped, ingress, body.as_bytes(), chunk, &capability)
        }
        "gemini" => {
            let ingress = gemini::request::Ingress::new(writer, store, identity(), operation, "m", limit).unwrap();
            let body = gemini_body().to_string();
            let capability = codec::gemini::request::GeminiCapability;
            published(&mut mapped, ingress, body.as_bytes(), chunk, &capability)
        }
        // A request published as one complete document.
        "search" => {
            let body = json!({"id":"s","extra":schema(),"text":long(40_000),"ladder":ladder()}).to_string();
            search::request(writer, identity(), body.as_bytes()).unwrap();
            mapped.output(&mapped.writer)
        }
        other => panic!("no protocol {other}"),
    }
}

/// FNV-1a, which is enough to notice a changed byte.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[test]
fn published_records_keep_their_bytes() {
    let cases = [
        ("anthropic", usize::MAX),
        ("anthropic", 1000),
        ("chat", usize::MAX),
        ("chat", 1000),
        ("responses", usize::MAX),
        ("responses", 1000),
        ("gemini", usize::MAX),
        ("gemini", 1000),
        ("search", usize::MAX),
    ];
    let actual: Vec<(&str, usize, usize, u64)> = cases
        .into_iter()
        .map(|(protocol, chunk)| {
            let bytes = records(protocol, chunk);
            (protocol, chunk, bytes.len(), hash(&bytes))
        })
        .collect();
    let expected = [
        ("anthropic", usize::MAX, 504_658, 3_293_558_743_232_204_910),
        ("anthropic", 1000, 554_636, 15_750_638_733_154_746_828),
        ("chat", usize::MAX, 507_956, 1_990_983_963_434_499_368),
        ("chat", 1000, 547_430, 13_734_978_259_813_614_285),
        ("responses", usize::MAX, 633_548, 16_316_172_414_043_512_282),
        ("responses", 1000, 678_458, 7_665_908_586_781_471_906),
        ("gemini", usize::MAX, 664_670, 9_236_072_755_362_736_085),
        ("gemini", 1000, 709_366, 11_648_298_182_739_834_265),
        ("search", usize::MAX, 357_545, 2_527_812_065_410_310_454),
    ];
    assert_eq!(actual, expected);
}
