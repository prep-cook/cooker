use super::*;

const PATH: &[&str] = &["", r#"{"path""#, r#": "stor"#, r#"y.txt""#];

fn block(index: usize, content: Value) -> Value {
    json!({"type":"content_block_start","index":index,"content_block":content})
}

fn tool(index: usize, name: &str) -> Value {
    block(
        index,
        json!({"type":"tool_use","id":format!("toolu_{index}"),"name":name,"input":{}}),
    )
}

fn stop(index: usize) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn fragments(index: usize, parts: &[&str]) -> Vec<Value> {
    parts
        .iter()
        .map(|part| {
            json!({"type":"content_block_delta","index":index,
        "delta":{"type":"input_json_delta","partial_json":part}})
        })
        .collect()
}

fn message(blocks: Vec<Value>, reason: &str) -> Vec<Value> {
    let mut rows = vec![
        json!({"type":"message_start","message":{"id":"msg_cut","type":"message",
        "role":"assistant","model":"m","content":[],"usage":{"input_tokens":5,"output_tokens":1}}}),
    ];
    rows.extend(blocks);
    rows.push(
        json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},
        "usage":{"input_tokens":5,"output_tokens":32}}),
    );
    rows.push(json!({"type":"message_stop"}));
    rows
}

fn buffered(blocks: Vec<Value>, reason: &str) -> (Value, Vec<Value>) {
    let (output, canonical) = response(
        &sse(&message(blocks, reason)),
        BodyMode::Streaming,
        BodyMode::Buffered,
        Operation::Generate,
        7,
    );
    (serde_json::from_slice(&output).unwrap(), canonical)
}

fn tool_end(row: &Value) -> bool {
    row["x_ck"]["tool_index"].is_u64() && row["status"].is_string()
}

#[test]
fn cut_tool_stream_buffers_only_complete_input_members() {
    for (parts, stopped, reason, input, status) in [
        (PATH, false, "max_tokens", json!({"path":"story.txt"}), "incomplete"),
        (&[""][..], false, "max_tokens", json!({}), "incomplete"),
        (&[""][..], true, "max_tokens", json!({}), "completed"),
        (&[""][..], true, "tool_use", json!({}), "completed"),
    ] {
        let mut blocks = vec![tool(0, "write_file"), json!({"type":"ping"})];
        blocks.extend(fragments(0, parts));
        if stopped {
            blocks.push(stop(0));
        }
        let (answer, canonical) = buffered(blocks, reason);
        assert_eq!(answer["content"][0]["input"], input, "{answer}");
        assert_eq!(answer["stop_reason"], reason, "{answer}");
        assert_eq!(answer["usage"], json!({"input_tokens":5,"output_tokens":32}));
        let end = canonical.iter().find(|row| tool_end(row)).unwrap();
        assert_eq!(end["status"], status, "{end}");
    }
}

#[test]
fn cut_tool_only_affects_the_last_block_after_a_call_or_thinking() {
    let mut first_call = vec![tool(0, "get_time"), json!({"type":"ping"})];
    first_call.extend(fragments(0, &["", r#"{"zone":"Australia/Sydney"}"#]));
    let empty_call = vec![tool(0, "get_time"), fragments(0, &[""]).pop().unwrap()];
    let thinking = vec![
        block(0, json!({"type":"thinking","thinking":""})),
        json!({"type":"ping"}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
    ];
    for (mut blocks, first_type, statuses) in [
        (first_call, "tool_use", &["completed", "incomplete"][..]),
        (empty_call, "tool_use", &["completed", "incomplete"][..]),
        (thinking, "thinking", &["incomplete"][..]),
    ] {
        blocks.extend([stop(0), tool(1, "write_file")]);
        blocks.extend(fragments(1, PATH));
        let (answer, canonical) = buffered(blocks, "max_tokens");
        assert_eq!(answer["content"][0]["type"], first_type, "{answer}");
        assert_eq!(answer["content"][1]["input"], json!({"path":"story.txt"}), "{answer}");
        let ends = canonical
            .iter()
            .filter(|row| tool_end(row))
            .map(|row| row["status"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ends, statuses);
    }
}

#[test]
fn cut_tool_does_not_close_other_open_blocks_or_accept_other_stop_reasons() {
    for (blocks, reason) in [
        (vec![tool(0, "write_file")], "tool_use"),
        (vec![block(0, json!({"type":"text","text":""}))], "max_tokens"),
        (
            vec![block(
                0,
                json!({"type":"server_tool_use","id":"srvtoolu_0","name":"web_fetch","input":{}}),
            )],
            "max_tokens",
        ),
        (vec![tool(0, "get_time"), tool(1, "write_file")], "max_tokens"),
    ] {
        let mut mapped = Mapped::new();
        let mut ingress = codec::anthropic::response::Ingress::new(
            &mut mapped.writer,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Streaming,
            1024 * 1024,
        )
        .unwrap();
        let result = ingress.advance(&mut mapped.writer, &sse(&message(blocks, reason)));
        assert!(matches!(result, Err(codec::Error::Truncated)), "{result:?}");
    }
}
