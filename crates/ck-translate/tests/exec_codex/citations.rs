//! Citations of a Codex answer at a Chat client: a web citation arrives in Chat's form, counted
//! in the joined message, and an annotation without a Chat form does not cost the answer.

use ck_provider::codec::{BodyMode, Operation};
use serde_json::{Value, json};

use crate::common::*;
use crate::support::Streams;
use crate::support::upstream::{Reply, StreamUpstream};

fn cited(url: &str, start: u64, end: u64) -> Value {
    json!({"type": "url_citation", "start_index": start, "end_index": end, "url": url, "title": "A"})
}

fn chat_citation(url: &str, start: u64, end: u64) -> Value {
    json!({"type": "url_citation",
        "url_citation": {"start_index": start, "end_index": end, "url": url, "title": "A"}})
}

/// A Codex stream of one message with these text parts and their annotations.
fn answer(parts: &[(&str, Vec<Value>)]) -> String {
    let mut records = vec![
        json!({"type": "response.created", "response": {"id": "resp_1", "object": "response", "created_at": 1,
            "status": "in_progress", "model": MODEL, "output": []}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message",
            "status": "in_progress", "role": "assistant", "content": []}}),
    ];
    let mut content = Vec::new();
    for (index, (text, annotations)) in parts.iter().enumerate() {
        let mut push = |kind: &str, members: Value| {
            let mut record = json!({"type": kind, "item_id": "msg_1", "output_index": 0, "content_index": index});
            for (name, value) in members.as_object().unwrap() {
                record[name] = value.clone();
            }
            records.push(record);
        };
        let part = json!({"type": "output_text", "text": text, "annotations": annotations});
        push(
            "response.content_part.added",
            json!({"part": {"type": "output_text", "text": "", "annotations": []}}),
        );
        push("response.output_text.delta", json!({"delta": text}));
        for (at, annotation) in annotations.iter().enumerate() {
            push(
                "response.output_text.annotation.added",
                json!({"annotation_index": at, "annotation": annotation}),
            );
        }
        push("response.output_text.done", json!({"text": text}));
        push("response.content_part.done", json!({"part": part}));
        content.push(part);
    }
    records.extend([
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "msg_1", "type": "message",
            "status": "completed", "role": "assistant", "content": content}}),
        json!({"type": "response.completed", "response": {"id": "resp_1", "object": "response", "created_at": 1,
            "status": "completed", "model": MODEL, "output": [],
            "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}}}),
    ]);
    records
        .iter()
        .map(|record| event(record["type"].as_str().unwrap(), &record.to_string()))
        .collect()
}

/// Asserts that a buffered and a streaming Chat client both get the whole answer: the joined
/// `text`, exactly these `annotations`, and a normal end.
async fn assert_chat(parts: &[(&str, Vec<Value>)], text: &str, annotations: &[Value]) {
    let upstream = StreamUpstream::start([Reply::sse(answer(parts))]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, CHAT, 64).await;
    let (outcome, _, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();

    let out = egress(&streams, "chat", &mut stream, id, BodyMode::Buffered).await;
    let body: Value = serde_json::from_str(&out).unwrap();
    let mut message = json!({"role": "assistant", "content": text});
    if !annotations.is_empty() {
        message["annotations"] = json!(annotations);
    }
    assert_eq!(
        body["choices"],
        json!([{"index": 0, "message": message, "finish_reason": "stop"}]),
        "{out}"
    );

    let out = egress(&streams, "chat", &mut stream, id, BodyMode::Streaming).await;
    assert!(out.ends_with("data: [DONE]\n\n"), "{out}");
    let (mut content, mut seen, mut finishes) = (String::new(), Vec::new(), Vec::new());
    for line in out.lines().filter_map(|line| line.strip_prefix("data: ")) {
        if line == "[DONE]" {
            continue;
        }
        let chunk: Value = serde_json::from_str(line).unwrap();
        assert_eq!(chunk["object"], "chat.completion.chunk", "{chunk}");
        for choice in chunk["choices"].as_array().unwrap() {
            let delta = &choice["delta"];
            content.push_str(delta["content"].as_str().unwrap_or_default());
            seen.extend(delta["annotations"].as_array().into_iter().flatten().cloned());
            finishes.extend(choice["finish_reason"].as_str().map(str::to_owned));
        }
    }
    assert_eq!(content, text, "{out}");
    assert_eq!(seen, annotations, "{out}");
    assert_eq!(finishes, ["stop"], "{out}");
}

#[tokio::test]
async fn a_web_citation_reaches_a_chat_client_in_chat_form() {
    let url = "https://example.invalid/a";
    assert_chat(
        &[("cited answer", vec![cited(url, 0, 5)])],
        "cited answer",
        &[chat_citation(url, 0, 5)],
    )
    .await;
}

/// The first part has two characters, three UTF-16 units and seven UTF-8 bytes, so only an
/// offset in characters gives these indexes.
#[tokio::test]
async fn citations_of_a_second_part_count_from_the_start_of_the_message() {
    let (first, second) = ("https://example.invalid/a", "https://example.invalid/b");
    assert_chat(
        &[
            ("前🙂", vec![cited(first, 0, 1)]),
            ("引用", vec![cited(second, 0, 2), cited(first, 1, 2)]),
        ],
        "前🙂引用",
        &[
            chat_citation(first, 0, 1),
            chat_citation(second, 2, 4),
            chat_citation(first, 3, 4),
        ],
    )
    .await;
}

#[tokio::test]
async fn annotations_without_a_chat_form_are_left_out_of_the_answer() {
    let url = "https://example.invalid/a";
    let file = json!({"type": "file_citation", "file_id": "file_1", "filename": "a.txt", "index": 3});
    let container = json!({"type": "container_file_citation", "container_id": "c_1", "file_id": "file_2",
        "filename": "b.txt", "start_index": 0, "end_index": 4});
    let path = json!({"type": "file_path", "file_id": "file_3", "index": 1});
    assert_chat(&[("filed answer", vec![file.clone()])], "filed answer", &[]).await;
    assert_chat(
        &[("filed answer", vec![file, container, cited(url, 0, 5), path])],
        "filed answer",
        &[chat_citation(url, 0, 5)],
    )
    .await;
}
