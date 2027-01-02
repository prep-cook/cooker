use super::{RESPONSES, codec, identity, json};
use crate::{BodyMode, Direction, Mapped, Operation, ResponseIngress, Value, assert_invalid_input, events, response};
use std::collections::BTreeMap;

// These fixtures include adapter fragments, not just complete Messages streams.
fn expected(rows: &[Value]) -> Option<(Vec<Value>, Value)> {
    let mut started = false;
    let mut finished = false;
    let mut stopped = false;
    let mut blocks = Vec::new();
    let mut indices = BTreeMap::new();
    let mut arguments: BTreeMap<u64, String> = BTreeMap::new();
    let mut open = std::collections::BTreeSet::new();
    let mut reason = Value::Null;
    for row in rows {
        if stopped {
            return None;
        }
        match row["type"].as_str()? {
            "message_start" => {
                if started {
                    return None;
                }
                started = true;
            }
            "content_block_start" => {
                if !started || finished {
                    return None;
                }
                let index = row["index"].as_u64()?;
                if indices.insert(index, blocks.len()).is_some() {
                    return None;
                }
                let block = start_block(&row["content_block"], &blocks)?;
                blocks.push(block);
                open.insert(index);
            }
            "content_block_delta" => {
                let index = row["index"].as_u64()?;
                if !open.contains(&index) {
                    return None;
                }
                apply_delta(&mut blocks[*indices.get(&index)?], &mut arguments, index, &row["delta"])?;
            }
            "content_block_stop" => {
                let index = row["index"].as_u64()?;
                if !open.remove(&index) {
                    return None;
                }
                close_block(&mut blocks[*indices.get(&index)?], arguments.remove(&index))?;
            }
            "message_delta" => {
                if !started || !row["delta"].is_object() {
                    return None;
                }
                if row["delta"]["stop_reason"].is_string() {
                    if finished {
                        return None;
                    }
                    reason = row["delta"]["stop_reason"].clone();
                    if !open.is_empty() {
                        close_open_cut(&mut blocks, &indices, &mut arguments, &mut open, &reason)?;
                    }
                    finished = true;
                }
            }
            "message_stop" => {
                if !started || !open.is_empty() {
                    return None;
                }
                // `message_stop` completes the message without a stop reason too; the
                // client sees the ordinary end of turn.
                if !finished {
                    reason = json!("end_turn");
                }
                stopped = true;
            }
            "error" => return None,
            _ => {}
        }
    }
    stopped.then_some((blocks, reason))
}

fn close_open_cut(
    blocks: &mut [Value],
    indices: &BTreeMap<u64, usize>,
    arguments: &mut BTreeMap<u64, String>,
    open: &mut std::collections::BTreeSet<u64>,
    reason: &Value,
) -> Option<()> {
    let index = open.pop_first()?;
    if !open.is_empty()
        || *indices.get(&index)? != blocks.len().checked_sub(1)?
        || !matches!(reason.as_str(), Some("max_tokens" | "model_context_window_exceeded"))
    {
        return None;
    }
    let block = blocks.last_mut()?;
    if !(block["type"] == "tool_use" || (block["type"] == "server_tool_use" && block["name"] == "web_search")) {
        return None;
    }
    // In these recordings each cut object has either all of its members or none.
    let input = match arguments.remove(&index).filter(|text| !text.is_empty()) {
        Some(text) => match serde_json::from_str::<Value>(&text) {
            Ok(object) if object.is_object() => object,
            Err(error) if error.is_eof() => json!({}),
            _ => return None,
        },
        None => json!({}),
    };
    block["input"] = input;
    Some(())
}

fn start_block(content_block: &Value, blocks: &[Value]) -> Option<Value> {
    let mut block = content_block.clone();
    // Egress gives an unsigned thinking block the empty signature the API sends.
    if block["type"] == "thinking" && block.get("signature").is_none() {
        block["signature"] = json!("");
    }
    if matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use")) {
        block["id"].as_str()?;
        block["name"].as_str()?;
    }
    // A server tool result joins the tool block it names; one naming none is invalid.
    if block["type"]
        .as_str()
        .is_some_and(|kind| kind.ends_with("_tool_result"))
    {
        let id = block["tool_use_id"].as_str()?;
        if !blocks
            .iter()
            .any(|b: &Value| b["id"] == id && b["type"].as_str().is_some_and(|k| k.ends_with("_use")))
        {
            return None;
        }
    }
    Some(block)
}

/// Applies one content block delta to the expected block; `None` for an invalid delta.
fn apply_delta(block: &mut Value, arguments: &mut BTreeMap<u64, String>, index: u64, delta: &Value) -> Option<()> {
    match delta["type"].as_str()? {
        "text_delta" | "thinking_delta" | "signature_delta" => {
            let field = match delta["type"].as_str()? {
                "text_delta" => "text",
                "thinking_delta" => "thinking",
                _ => "signature",
            };
            let mut text = block[field].as_str().unwrap_or_default().to_owned();
            text.push_str(delta[field].as_str()?);
            block[field] = json!(text);
        }
        "input_json_delta" => arguments
            .entry(index)
            .or_default()
            .push_str(delta["partial_json"].as_str()?),
        "citations_delta" => {
            if block.get("citations").is_none() {
                block["citations"] = json!([]);
            }
            block["citations"].as_array_mut()?.push(delta["citation"].clone());
        }
        _ => {}
    }
    Some(())
}

/// Completes a stopped block's tool input; `None` when a tool input is not an object.
fn close_block(block: &mut Value, arguments: Option<String>) -> Option<()> {
    if let Some(text) = arguments {
        block["input"] = serde_json::from_str(&text).ok()?;
    }
    if matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use"))
        && block.get("input").is_some_and(|input| !input.is_object())
    {
        return None;
    }
    Some(())
}

#[test]
fn every_recorded_native_sse_stream_obeys_lifecycle_and_preserves_payloads() {
    for (stem, corpus) in RESPONSES {
        let corpus: Value = serde_json::from_str(corpus).unwrap();
        let mut exercised = 0;
        for (index, fixture) in corpus["fixtures"].as_array().unwrap().iter().enumerate() {
            if fixture["path"] != "stream" {
                continue;
            }
            exercised += 1;
            let id = format!("{stem}.json / {} / occurrence {index}", fixture["name"]);
            let mut input = Vec::new();
            for line in fixture["lines"].as_array().unwrap() {
                input.extend_from_slice(line.as_str().unwrap().as_bytes());
                input.extend_from_slice(b"\n\n");
            }
            let rows: Vec<Value> = std::str::from_utf8(&input)
                .unwrap()
                .lines()
                // SSE allows `data:` without the space.
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|line| serde_json::from_str(line).unwrap_or_else(|_| json!({"type":"error"})))
                .collect();
            if let Some((blocks, reason)) = expected(&rows) {
                let (output, _) = response(
                    &input,
                    BodyMode::Streaming,
                    BodyMode::Buffered,
                    Operation::Generate,
                    input.len(),
                );
                let body: Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(body["content"], json!(blocks), "{id}");
                assert_eq!(body["stop_reason"], reason, "{id}");
            } else {
                assert_invalid_stream(&input, &rows, &id);
            }
        }
        assert!(exercised > 0, "{stem} has no streaming recordings");
    }
}

fn assert_invalid_stream(input: &[u8], rows: &[Value], id: &str) {
    let mut mapped = Mapped::new();
    let mut ingress = ck_provider::codec::anthropic::response::Ingress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Streaming,
        1024 * 1024,
    )
    .unwrap();
    let result = ingress
        .advance(&mut mapped.writer, input)
        .and_then(|()| ingress.finish(&mut mapped.writer));
    assert!(result.is_err(), "{id}: invalid source acquired success");
    assert!(
        !matches!(result, Err(codec::Error::Storage(_))),
        "{id}: source failure became storage exhaustion"
    );
    let raw = mapped.output(&mapped.writer);
    let output = std::str::from_utf8(&raw).unwrap();
    let terminal_prefix = rows
        .iter()
        .position(|row| row["type"] == "message_stop")
        .is_some_and(|stop| expected(&rows[..=stop]).is_some());
    if terminal_prefix {
        assert_eq!(output.matches("event: x_ck.done\n").count(), 1, "{id}");
        assert!(
            !output.contains("event: x_ck.error\n"),
            "{id}: a late record added a second terminal"
        );
    } else {
        assert!(!output.contains("event: x_ck.done\n"), "{id}");
        assert!(output.contains("event: x_ck.error\n"), "{id}");
        // The upstream's own error event fails the stream with its type; the
        // corpus reports `overloaded_error` or no type.
        match rows.iter().find(|row| row["type"] == "error").map(|row| &row["error"]) {
            Some(error) if error.is_object() => {
                let failure = events(&raw).pop().unwrap();
                let overloaded = error["type"] == "overloaded_error";
                assert_eq!(failure["status"], if overloaded { 529 } else { 502 }, "{id}");
                assert_eq!(
                    failure["type"],
                    if overloaded { "overloaded_error" } else { "api_error" }
                );
                assert_eq!(failure["message"], "Response failed", "{id}");
            }
            _ => assert_invalid_input(&raw, "upstream"),
        }
    }
}
