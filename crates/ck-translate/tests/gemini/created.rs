//! Every answer carries one creation time: the upstream's, else the time the answer started.

use super::blocks::{Client, run, upstream};
use super::{identity, semantic::Mapped};
use ck_provider::codec::{self, BodyMode, Operation, event::Direction};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// Every `created` and `created_at` number in client output.
fn times(output: &str) -> Vec<u64> {
    [r#""created":"#, r#""created_at":"#]
        .iter()
        .flat_map(|key| output.split(key).skip(1))
        .map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().unwrap()
        })
        .collect()
}

/// Checks that all times in `output` were read during the test, then writes them as 0 so
/// the rest can be compared exactly.
pub(super) fn timeless(output: &str, started: u64) -> String {
    let mut out = output.to_owned();
    for time in times(output) {
        assert!((started..=now()).contains(&time), "{time} in {output}");
        for key in ["created", "created_at"] {
            out = out.replace(&format!(r#""{key}":{time}"#), &format!(r#""{key}":0"#));
        }
    }
    out
}

fn sse(events: &[Value]) -> Vec<Vec<u8>> {
    events
        .iter()
        .map(|event| match event["type"].as_str() {
            Some(name) => format!("event: {name}\ndata: {event}\n\n").into_bytes(),
            None => format!("data: {event}\n\n").into_bytes(),
        })
        .collect()
}

/// Runs a stream for a Chat and a Responses client and checks that each gets one time in all
/// its events: `sent`, else one read while the answer ran.
macro_rules! check {
    ($ingress:expr, $chunks:expr, $sent:expr) => {
        for client in [Client::Chat, Client::Responses] {
            let started = now();
            let got = run(client, BodyMode::Streaming, $ingress, &$chunks, false)
                .steps
                .concat();
            assert_one_time(&got, started, $sent);
        }
    };
}

fn assert_one_time(got: &str, started: u64, sent: Option<u64>) {
    let times = times(got);
    assert!(times.len() > 1, "{got}");
    assert!(times.iter().all(|&time| time == times[0]), "{got}");
    match sent {
        Some(sent) => assert_eq!(times[0], sent, "{got}"),
        None => assert!((started..=now()).contains(&times[0]), "{got}"),
    }
}

#[test]
fn claude_answers_start_now() {
    // The leading ping starts the answer before the message names itself.
    let chunks = sse(&[
        json!({"type":"ping"}),
        json!({"type":"message_start","message":{"id":"msg_1","role":"assistant","model":"m","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    let ingress = |m: &mut Mapped| {
        codec::anthropic::response::Ingress::new(
            &mut m.writer,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Streaming,
            1024 * 1024,
        )
        .unwrap()
    };
    check!(ingress, chunks, None);
}

#[test]
fn gemini_answers_keep_the_upstream_time_or_start_now() {
    for (create_time, sent) in [(None, None), (Some("2026-01-01T00:00:00Z"), Some(1_767_225_600))] {
        // The new id on the last chunk rebuilds the chunk members.
        let mut chunks = [
            json!({"candidates":[{"content":{"parts":[{"text":"a"}]}}]}),
            json!({"candidates":[{"content":{"parts":[{"text":"b"}]},"finishReason":"STOP"}],"responseId":"r1"}),
        ];
        if let Some(time) = create_time {
            chunks[0]["createTime"] = time.into();
        }
        for client in [Client::Chat, Client::Responses] {
            let started = now();
            let got = upstream(client, BodyMode::Streaming, &chunks, false).steps.concat();
            assert_one_time(&got, started, sent);
        }
    }
}

#[test]
fn interactions_answers_start_now() {
    // The id arriving at the end rebuilds the chunk members.
    let chunks = sse(&[
        json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"hi"}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"interaction.completed","interaction":{"id":"int_1","status":"completed",
            "usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}}}),
    ]);
    let ingress = |m: &mut Mapped| {
        codec::interactions::response::Ingress::new(
            &mut m.writer,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Streaming,
            1024 * 1024,
        )
        .unwrap()
    };
    check!(ingress, chunks, None);
}

#[test]
fn responses_answers_keep_the_upstream_time_or_start_now() {
    for sent in [None, Some(7)] {
        let item = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"hi","annotations":[]}]});
        let response = |status: &str, output: Value| {
            let mut response = json!({"id":"resp_a","object":"response","model":"m","status":status,"output":output});
            if let Some(time) = sent {
                response["created_at"] = time.into();
            }
            response
        };
        let chunks = sse(&[
            json!({"type":"response.created","response":response("in_progress", json!([]))}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_1","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"hi"}),
            json!({"type":"response.output_text.done","output_index":0,"item_id":"msg_1","content_index":0,"text":"hi"}),
            json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_1","content_index":0,"part":item["content"][0]}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":response("completed", json!([item]))}),
        ]);
        let ingress = |m: &mut Mapped| {
            codec::responses::response::Ingress::new(
                &mut m.writer,
                identity(Direction::Response),
                Operation::Generate,
                BodyMode::Streaming,
                1024 * 1024,
            )
            .unwrap()
        };
        check!(ingress, chunks, sent);
    }
}

#[test]
fn chat_answers_keep_the_upstream_time_or_start_now() {
    for sent in [None, Some(7)] {
        let chunk = |delta: Value, finish: Value| {
            let mut chunk = json!({"id":"c","model":"m","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            if let Some(time) = sent {
                chunk["created"] = time.into();
            }
            chunk
        };
        let mut chunks = sse(&[
            chunk(json!({"content":"hi"}), Value::Null),
            chunk(json!({}), json!("stop")),
        ]);
        chunks.push(b"data: [DONE]\n\n".to_vec());
        let ingress = |m: &mut Mapped| {
            codec::chat::response::Ingress::new(
                &mut m.writer,
                &m.store,
                identity(Direction::Response),
                Operation::Generate,
                BodyMode::Streaming,
                1024 * 1024,
            )
            .unwrap()
        };
        check!(ingress, chunks, sent);
    }
}
