//! Assembling tool calls, thoughts and text from hand-built frames, for the buffered
//! response and for the contract stream.

use super::*;
use crate::devin_wire::wrap_envelope;
use futures_util::StreamExt;

fn field(num: u32, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    pb::bytes(&mut out, num, value);
    out
}

fn tool(id: &str, name: &str, args: &str, invalid: &str) -> Vec<u8> {
    let mut t = Vec::new();
    for (num, value) in [(1, id), (2, name), (3, args), (4, invalid)] {
        if !value.is_empty() {
            pb::bytes(&mut t, num, value.as_bytes());
        }
    }
    field(6, &t)
}

/// The frames followed by an end-of-stream trailer.
fn reader(frames: &[Vec<u8>]) -> FrameReader {
    let mut body: Vec<u8> = frames.iter().flat_map(|f| wrap_envelope(f)).collect();
    body.extend_from_slice(&[FLAG_END_STREAM, 0, 0, 0, 2]);
    body.extend_from_slice(b"{}");
    FrameReader::new(futures_util::stream::iter([Ok(Bytes::from(body))]).boxed())
}

/// Interaction IDs are random.
fn masked(text: &[u8]) -> String {
    let re = regex::Regex::new("interaction_[0-9a-f-]{12}").unwrap();
    re.replace_all(&String::from_utf8_lossy(text), "ID").into_owned()
}

#[tokio::test]
async fn buffered_frames_assemble_in_order() {
    let mut stop = Vec::new();
    pb::uint(&mut stop, 5, 2);
    let mut usage = Vec::new();
    pb::uint(&mut usage, 2, 2);
    pb::uint(&mut usage, 3, 3);
    let frames = [
        [field(9, b"th"), field(10, b"sig"), field(21, b"kind"), field(99, b"?")].concat(),
        field(3, b"before "),
        [tool("t1", "f", "{\"x\":", ""), field(3, b"mid ")].concat(),
        [tool("", "", "1}", ""), field(99, b"?")].concat(),
        tool("t2", "g", "", "raw"),
        [field(3, b"after"), field(7, &usage), stop].concat(),
    ];
    let (result, log) = consume_frames(reader(&frames), "m", b"{}", true).await;
    let (out, usage_model) = result.unwrap();
    assert_eq!(usage_model, b"");
    assert_eq!(
        masked(&out),
        r#"{"id":"ID","model":"m","status":"completed","steps":[{"type":"thought","content":[{"type":"text","text":"th"}],"signature":"sig","thought_signature":"sig"},{"type":"model_output","content":[{"type":"text","text":"before "}]},{"type":"function_call","name":"f","id":"t1","call_id":"t1","arguments":{"x":1}},{"type":"function_call","name":"g","id":"t2","call_id":"t2","arguments":"raw","invalid_json_str":true},{"type":"model_output","content":[{"type":"text","text":"mid after"}]}],"usage":{"total_input_tokens":2,"total_output_tokens":3,"total_cached_tokens":0}}"#
    );
    let log = log.unwrap();
    assert_eq!((log.status.as_str(), log.frames), ("completed", 7));
    assert_eq!(log.content, b"before mid after");
    assert_eq!(log.thinking, b"th");
    assert_eq!(log.signature, b"sig");
    assert_eq!(log.signature_type, b"kind");
    assert_eq!(log.unknown_fields, [99]);
    assert_eq!(log.tool_calls.len(), 2);
    assert_eq!(log.usage.unwrap().completion_tokens, 3);
}

fn events(json: &[&str]) -> Vec<String> {
    json.iter().map(|e| format!("data: {e}\n\n")).collect()
}

async fn streamed(contract: bool, frames: &[Vec<u8>]) -> Vec<String> {
    let claude = ClaudeInputTokens::new(
        Format::Interactions,
        Format::Interactions,
        Format::Interactions,
        Bytes::new(),
    );
    let mut stream = DevinStream::new(
        "m".into(),
        Format::Interactions,
        None,
        claude,
        reader(frames),
        Default::default(),
        Default::default(),
    );
    stream.contract = contract;
    let items: Vec<_> = stream.run().collect().await;
    items.into_iter().map(|item| masked(&item.unwrap())).collect()
}

/// Text, then a call whose name arrives after its first arguments, then a second call.
fn late_name_frames() -> [Vec<u8>; 4] {
    [
        field(3, b"text"),
        tool("t1", "", "{", ""),
        tool("", "f", "}", ""),
        [tool("t2", "g", "", "raw"), field(3, b"tail")].concat(),
    ]
}

#[tokio::test]
async fn contract_stream_holds_a_call_until_it_is_named() {
    assert_eq!(
        streamed(true, &late_name_frames()).await,
        events(&[
            r#"{"event_type":"interaction.created","interaction":{"id":"ID","model":"m"}}"#,
            r#"{"event_type":"step.start","index":0,"step":{"type":"model_output"}}"#,
            r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":"text"}}"#,
            r#"{"event_type":"step.stop","index":0}"#,
            r#"{"event_type":"step.start","index":1,"step":{"type":"function_call","name":"f","id":"t1","call_id":"t1","arguments":{}}}"#,
            r#"{"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"{}"}}"#,
            r#"{"event_type":"step.start","index":2,"step":{"type":"function_call","name":"g","id":"t2","call_id":"t2","arguments":{}}}"#,
            r#"{"event_type":"step.delta","index":2,"delta":{"type":"arguments_delta","arguments":"raw","invalid_json_str":true}}"#,
            r#"{"event_type":"step.stop","index":1}"#,
            r#"{"event_type":"step.stop","index":2}"#,
            r#"{"event_type":"step.start","index":3,"step":{"type":"model_output"}}"#,
            r#"{"event_type":"step.delta","index":3,"delta":{"type":"text","text":"tail"}}"#,
            r#"{"event_type":"step.stop","index":3}"#,
            r#"{"event_type":"interaction.completed","interaction":{"id":"ID","model":"m","status":"completed"}}"#,
            r#"[DONE]"#,
        ])
    );
}

#[tokio::test]
async fn legacy_stream_restarts_a_call_when_it_is_named() {
    assert_eq!(
        streamed(false, &late_name_frames()).await,
        events(&[
            r#"{"event_type":"interaction.created","interaction":{"id":"ID","model":"m"}}"#,
            r#"{"event_type":"step.start","index":0,"step":{"type":"model_output"}}"#,
            r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":"text"}}"#,
            r#"{"event_type":"step.stop","index":0}"#,
            r#"{"event_type":"step.start","index":1,"step":{"type":"function_call","name":"","id":"t1","call_id":"t1","arguments":{}}}"#,
            r#"{"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"{"}}"#,
            r#"{"event_type":"step.start","index":1,"step":{"type":"function_call","name":"f","id":"t1","call_id":"t1","arguments":{}}}"#,
            r#"{"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"}"}}"#,
            r#"{"event_type":"step.start","index":2,"step":{"type":"function_call","name":"g","id":"t2","call_id":"t2","arguments":{}}}"#,
            r#"{"event_type":"step.delta","index":2,"delta":{"type":"arguments_delta","arguments":"raw","invalid_json_str":true}}"#,
            r#"{"event_type":"step.stop","index":1}"#,
            r#"{"event_type":"step.stop","index":2}"#,
            r#"{"event_type":"step.start","index":3,"step":{"type":"model_output"}}"#,
            r#"{"event_type":"step.delta","index":3,"delta":{"type":"text","text":"tail"}}"#,
            r#"{"event_type":"step.stop","index":3}"#,
            r#"{"event_type":"interaction.completed","interaction":{"id":"ID","model":"m","status":"completed","usage":{"total_input_tokens":0,"total_output_tokens":0,"total_cached_tokens":0}}}"#,
            r#"[DONE]"#,
        ])
    );
}
