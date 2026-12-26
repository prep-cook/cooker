use super::*;

/// A client answer by meaning: its text, stop reason and reported usage.
#[derive(Debug, PartialEq, Default)]
pub(super) struct Meaning {
    pub(super) text: String,
    pub(super) stop: Option<String>,
    usage: Vec<(String, i64)>,
}

/// The JSON documents of client bytes: one buffered body, or every SSE `data:` value.
pub(super) fn documents(bytes: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    match serde_json::from_str(trimmed) {
        Ok(Value::Object(map)) => return vec![Value::Object(map)],
        Ok(Value::Array(values)) => return values,
        _ => {}
    }
    trimmed
        .lines()
        .filter_map(|l| l.trim().strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect()
}

/// The recorded client answer's documents.
fn recorded(s: &Value) -> Vec<Value> {
    if let Some(output) = s["output"].as_str() {
        return documents(output.as_bytes());
    }
    // A Gemini stream is compared with the recorded native Gemini
    // bytes, not the Go translator's lossy reconstruction of a relay chunk.
    if s["source"] == "gemini" && s["op"] == "stream" && s["error"].is_null() {
        return s["replies"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["type"] == "stream_chunk")
            .flat_map(|r| documents(r["payload"]["data"].as_str().unwrap().as_bytes()))
            .collect();
    }
    s["chunks"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| documents(c.as_str().unwrap().as_bytes()))
        .collect()
}

fn usage(out: &mut Vec<(String, i64)>, object: &Value, keys: &[&str]) {
    for key in keys {
        if let Some(n) = object.get(*key).and_then(Value::as_i64) {
            out.retain(|(k, _)| k != key);
            out.push(((*key).to_owned(), n));
        }
    }
}

pub(super) fn meaning(source: &str, docs: &[Value]) -> Meaning {
    let mut m = Meaning::default();
    for d in docs {
        match source {
            "openai" => {
                let choice = &d["choices"][0];
                for path in ["delta", "message"] {
                    if let Some(text) = choice[path]["content"].as_str() {
                        m.text.push_str(text);
                    }
                }
                if let Some(stop) = choice["finish_reason"].as_str() {
                    m.stop = Some(stop.into());
                }
                usage(
                    &mut m.usage,
                    &d["usage"],
                    &["prompt_tokens", "completion_tokens", "total_tokens"],
                );
            }
            "claude" => {
                if let Some(text) = d["delta"]["text"].as_str() {
                    m.text.push_str(text);
                }
                for block in d["content"].as_array().into_iter().flatten() {
                    m.text.push_str(block["text"].as_str().unwrap_or_default());
                }
                for stop in [&d["stop_reason"], &d["delta"]["stop_reason"]] {
                    if let Some(stop) = stop.as_str() {
                        m.stop = Some(stop.into());
                    }
                }
                usage(&mut m.usage, &d["usage"], &["output_tokens"]);
            }
            "openai-response" => {
                if d["type"] == "response.output_text.delta" {
                    m.text.push_str(d["delta"].as_str().unwrap_or_default());
                }
                let response = if d["object"] == "response" { d } else { &d["response"] };
                if d["object"] == "response" {
                    for item in response["output"].as_array().into_iter().flatten() {
                        for part in item["content"].as_array().into_iter().flatten() {
                            m.text.push_str(part["text"].as_str().unwrap_or_default());
                        }
                    }
                }
                if let Some(status) = response["status"].as_str().filter(|s| *s != "in_progress") {
                    m.stop = Some(status.into());
                }
                usage(
                    &mut m.usage,
                    &response["usage"],
                    &["input_tokens", "output_tokens", "total_tokens"],
                );
            }
            _ => {
                let candidate = &d["candidates"][0];
                for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
                    m.text.push_str(part["text"].as_str().unwrap_or_default());
                }
                if let Some(stop) = candidate["finishReason"].as_str() {
                    m.stop = Some(stop.into());
                }
                usage(
                    &mut m.usage,
                    &d["usageMetadata"],
                    &["promptTokenCount", "candidatesTokenCount", "totalTokenCount"],
                );
                usage(&mut m.usage, d, &["totalTokens", "input_tokens"]);
            }
        }
    }
    if source == "claude" {
        for d in docs {
            usage(&mut m.usage, d, &["input_tokens"]);
        }
    }
    m.usage.sort();
    m
}

/// Historical transport fields stay exact; request policy comes from the client input
/// (the baseline's `aistudio_expectations::frame`).
pub(super) fn check_frame(s: &Value, actual: &str, recorded: &str) {
    let mut actual: Value = serde_json::from_str(actual).unwrap();
    let mut recorded: Value = serde_json::from_str(recorded).unwrap();
    let id = actual["id"].as_str().unwrap().to_owned();
    actual["id"] = json!("ID");
    let sent = actual["payload"]["sent_at"].as_str().unwrap();
    assert!(
        sent.len() >= 20 && sent.as_bytes()[10] == b'T',
        "{}: sent_at {sent}",
        s["name"]
    );
    actual["payload"]["sent_at"] = json!("SENT_AT");
    assert!(!id.is_empty());
    check_body(
        s,
        actual["payload"]["body"].as_str().unwrap().as_bytes(),
        recorded["payload"]["body"].as_str().unwrap(),
    );
    actual["payload"].as_object_mut().unwrap().remove("body");
    recorded["payload"].as_object_mut().unwrap().remove("body");
    assert_eq!(actual, recorded, "{}: relayed transport frame", s["name"]);
}

fn check_body(s: &Value, actual: &[u8], recorded: &str) {
    let mut actual: Value = serde_json::from_slice(actual).unwrap();
    let mut recorded: Value = serde_json::from_str(recorded).unwrap();
    let input: Value = serde_json::from_str(s["payload"].as_str().unwrap()).unwrap();
    if s["op"] != "count" {
        if s["source"] == "gemini" {
            for key in ["safetySettings", "tools"] {
                assert_eq!(actual.get(key), input.get(key), "{}: {key}", s["name"]);
                actual.as_object_mut().unwrap().remove(key);
                recorded.as_object_mut().unwrap().remove(key);
            }
            for key in [
                "maxOutputTokens",
                "responseMimeType",
                "responseSchema",
                "responseJsonSchema",
            ] {
                assert_eq!(
                    actual["generationConfig"].get(key),
                    input["generationConfig"].get(key),
                    "{}: {key}",
                    s["name"]
                );
                remove_control(&mut actual, key);
                remove_control(&mut recorded, key);
            }
        } else if s["source"] == "claude" {
            assert_eq!(
                actual["generationConfig"].get("maxOutputTokens"),
                input.get("max_tokens"),
                "{}: maxOutputTokens",
                s["name"]
            );
            remove_control(&mut actual, "maxOutputTokens");
            remove_control(&mut recorded, "maxOutputTokens");
        }
    }
    assert_eq!(actual, recorded, "{}: unchanged request fields", s["name"]);
}

fn remove_control(body: &mut Value, key: &str) {
    if let Some(config) = body.get_mut("generationConfig").and_then(Value::as_object_mut) {
        config.remove(key);
        if config.is_empty() {
            body.as_object_mut().unwrap().remove("generationConfig");
        }
    }
}

pub(super) async fn assert_charged_once(total: Option<u64>) {
    let (quota, writer) = attempt_quota::limited_to_100().await;
    let mut scope = quota.admit("demo").unwrap().unwrap().scope();
    scope.observe(ck_quota::Usage {
        total,
        input: None,
        output: None,
    });
    assert_eq!(quota.settle(&mut scope).unwrap().charge, ck_quota::Charge::Reported(5));
    assert_eq!(quota.settle(&mut scope), Err(ck_quota::AlreadySettled));
    assert_eq!(quota.standing("demo").unwrap().used, 5);
    writer.shutdown().await.unwrap();
}

pub(super) async fn assert_outcome(s: &Value, name: &str, outcome: Outcome) {
    let want_error = s["error"].as_object().map(|e| {
        let status = e["status"].as_u64().unwrap() as u16;
        (
            if status == 0 { 500 } else { status },
            e["message"].as_str().unwrap().to_owned(),
        )
    });
    if s["source"] == "claude" && name.contains("malformed") {
        // The producer reports the sanitized canonical message. The Anthropic
        // renderer recreates the legacy protocol error object.
        let (_, body) = want_error.as_ref().unwrap();
        let error: Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            outcome.error,
            Some((502, error["error"]["message"].as_str().unwrap().to_owned())),
            "{name}"
        );
        let docs = documents(&outcome.client);
        assert_eq!(docs.last(), Some(&error), "{name}: error object");
        assert_eq!(
            meaning("claude", &docs).text,
            meaning("claude", &recorded(s)).text,
            "{name}: prior text"
        );
        assert!(
            !docs.iter().any(|d| d["type"] == "message_stop"),
            "{name}: failure is not a completed message"
        );
        assert_eq!(
            outcome.total_tokens,
            s["usage"]["total_tokens"].as_u64(),
            "{name}: reported usage on failure"
        );
    } else if let Some(error) = want_error {
        assert_eq!(outcome.error, Some(error), "{name}: error");
    } else if name == MULTI_EVENT_CHAT {
        // The owner chose to deliver both valid events instead of reproducing the old
        // relay-chunk truncation. Keep the original recording as the comparison oracle.
        assert_eq!(meaning("openai", &recorded(s)).text, "he");
        assert_eq!(outcome.error, None);
        let answer = meaning("openai", &documents(&outcome.client));
        assert_eq!(answer.text, "hello");
        assert_eq!(answer.stop.as_deref(), Some("stop"));
        assert!(outcome.client.ends_with(b"data: [DONE]\n\n"));
        assert_eq!(
            answer.usage,
            [
                ("completion_tokens".into(), 2),
                ("prompt_tokens".into(), 3),
                ("total_tokens".into(), 5)
            ]
        );
        assert_eq!(outcome.total_tokens, Some(5));
        assert_charged_once(outcome.total_tokens).await;
    } else {
        assert_eq!(outcome.error, None, "{name}: error");
        let source = s["source"].as_str().unwrap();
        assert_eq!(
            meaning(source, &documents(&outcome.client)),
            meaning(source, &recorded(s)),
            "{name}: client answer\n{}",
            String::from_utf8_lossy(&outcome.client)
        );
    }
}
