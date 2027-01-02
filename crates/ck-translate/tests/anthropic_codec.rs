#[path = "anthropic/history.rs"]
mod history;

#[path = "anthropic/incremental.rs"]
mod incremental;

#[path = "anthropic/review.rs"]
mod review;

#[path = "anthropic/findings.rs"]
mod findings;

#[path = "anthropic/golden.rs"]
mod golden;

#[path = "anthropic/blocks.rs"]
mod blocks;

#[path = "anthropic/policy.rs"]
mod policy;

#[path = "anthropic/compaction.rs"]
mod compaction;

#[path = "anthropic_codec/cut_tool.rs"]
mod cut_tool;

#[path = "anthropic_codec/harness.rs"]
mod harness;

#[path = "semantic/records.rs"]
mod semantic;

use ck_provider::codec;
use ck_translate::anthropic;
use codec::{
    BodyMode, Operation, RequestEgress, RequestIngress, ResponseEgress, ResponseIngress,
    event::{Direction, Identity, LocalId},
};
use harness::{
    assert_invalid_input, bytes, events, identity, request, request_fragmented, response, response_with_diagnostic,
    sse, stream,
};
use semantic::Mapped;
use serde_json::{Value, json};
use std::task::Poll;

#[test]
fn signed_history_tools_sampling_cache_and_unknowns_roundtrip() {
    let input = json!({"model":"m","max_tokens":100,"temperature":0.1,"top_p":0.9,"top_k":42,"system":[{"type":"text","text":"system","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"reason","signature":"a\n/=="},{"type":"tool_use","id":"c","name":"f","input":{"nested":[null,0]}},{"type":"text","text":"after"},{"type":"redacted_thinking","data":"secret=="}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"ok","is_error":false}]}],"tools":[{"name":"f","input_schema":{"type":"object","extra":[null,0]}}],"vendor":{"nested":[null,0]},"x_ck":{"attempt":999}});
    let (out, canonical) = request(&serde_json::to_vec(&input).unwrap(), Operation::Generate);
    let mut expected = input;
    expected["stream"] = json!(true);
    assert_eq!(out, expected);
    assert!(canonical.iter().all(|v| v["x_ck"]["attempt"] == 1));
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/messages/1/tool_calls/0/function/arguments/nested/0" && v["value"].is_null())
    );
}
#[test]
fn response_signatures_tools_and_ttl_survive_every_delivery_mode() {
    let buffered = json!({"id":"msg_a","type":"message","role":"assistant","model":"claude","content":[{"type":"thinking","thinking":"consider","signature":"signed/\nopaque=="},{"type":"redacted_thinking","data":"redacted=="},{"type":"tool_use","id":"call-A","name":"lookup","input":{"q":"值"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":7,"output_tokens":9,"cache_creation":{"ephemeral_5m_input_tokens":4,"ephemeral_1h_input_tokens":3}}});
    for upstream in [BodyMode::Buffered, BodyMode::Streaming] {
        let input = if upstream == BodyMode::Buffered {
            serde_json::to_vec(&buffered).unwrap()
        } else {
            sse(&stream())
        };
        for downstream in [BodyMode::Buffered, BodyMode::Streaming] {
            let (output, canonical) = response(&input, upstream, downstream, Operation::Generate, 1);
            let usage = canonical.iter().filter_map(|v| v.get("usage")).next_back().unwrap();
            assert_eq!(usage["input_tokens"], 12);
            assert_eq!(usage["total_tokens"], 21);
            assert_eq!(usage["cache_write_by_ttl"], json!({"300":4,"3600":3}));
            if downstream == BodyMode::Buffered {
                assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), buffered);
            } else {
                let wire = events(&output);
                let signature: String = wire.iter().filter_map(|v| v["delta"]["signature"].as_str()).collect();
                assert_eq!(signature, "signed/\nopaque==");
                assert!(wire.iter().any(|v| v["content_block"]["data"] == "redacted=="));
                let args: String = wire
                    .iter()
                    .filter_map(|v| v["delta"]["partial_json"].as_str())
                    .collect();
                assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), json!({"q":"值"}));
                assert_eq!(wire.last().unwrap()["type"], "message_stop");
            }
        }
    }
}
#[test]
fn tool_arguments_publish_before_block_stop() {
    let mut mapped = Mapped::new();
    let mut ingress = ck_provider::codec::anthropic::response::Ingress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Streaming,
        1024 * 1024,
    )
    .unwrap();
    ingress.advance(&mut mapped.writer, &sse(&stream()[..10])).unwrap();
    let canonical = events(&mapped.output(&mapped.writer));
    assert!(
        canonical
            .iter()
            .any(|v| v["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"] == "{\"q\":")
    );
    assert!(
        !std::str::from_utf8(&mapped.output(&mapped.writer))
            .unwrap()
            .contains("x_ck.tool.end")
    );
}
#[test]
fn count_tokens_is_not_generation_usage_and_compact_is_unsupported() {
    let (out, canonical) = request(
        br#"{"model":"m","messages":[{"role":"user","content":"hello"}]}"#,
        Operation::CountTokens,
    );
    assert!(out.get("stream").is_none());
    assert!(canonical.iter().any(|v| v["operation"] == "count_tokens"));
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/x_ck/operation" && v["value"] == "count_tokens")
    );
    let (out, canonical) = response(
        br#"{"input_tokens":0,"detail":{"unknown":null}}"#,
        BodyMode::Buffered,
        BodyMode::Buffered,
        Operation::CountTokens,
        1,
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out).unwrap(),
        json!({"input_tokens":0,"detail":{"unknown":null}})
    );
    assert!(canonical.iter().all(|v| v.get("usage").is_none()));
    let mut mapped = Mapped::new();
    assert!(matches!(
        anthropic::request::Ingress::new(
            &mut mapped.writer,
            &mapped.store,
            identity(Direction::Request),
            Operation::Compact,
            1024
        ),
        Err(codec::Error::Unsupported)
    ));
    assert!(matches!(
        ck_provider::codec::anthropic::response::Ingress::new(
            &mut mapped.writer,
            identity(Direction::Response),
            Operation::CountTokens,
            BodyMode::Streaming,
            1024
        ),
        Err(codec::Error::Unsupported)
    ));
}
#[test]
fn partial_usage_and_null_never_become_zero_or_additive_deltas() {
    // Rows: the gateway total `x_ck.total_tokens` on `message_start` (absent: derived from
    // input and output); the client delivery; the final canonical total.
    for (reported, downstream, total) in [
        (None, BodyMode::Buffered, 13),
        (None, BodyMode::Streaming, 13),
        (Some(20), BodyMode::Buffered, 20),
        (Some(20), BodyMode::Streaming, 20),
    ] {
        let mut rows = stream();
        rows[0]["message"]["usage"] = json!({"input_tokens":4,"output_tokens":0,"cache_read_input_tokens":null});
        if let Some(reported) = reported {
            rows[0]["message"]["usage"]["x_ck"] = json!({"total_tokens":reported});
        }
        rows.insert(13, json!({"type":"message_delta","delta":{},"usage":{"output_tokens":7,"cache_read_input_tokens":0,"cache_creation_input_tokens":2}}));
        let (output, canonical) = response(&sse(&rows), BodyMode::Streaming, downstream, Operation::Generate, 11);
        let snapshots: Vec<_> = canonical.iter().filter_map(|v| v.get("usage")).collect();
        // An omitted or null cache count adds 0 to the inclusive input but is never reported as 0.
        assert_eq!(snapshots[0]["input_tokens"], 4);
        assert!(snapshots[0].get("cache_read_tokens").is_none());
        let last = snapshots.last().unwrap();
        assert_eq!(last["input_tokens"], 6);
        assert_eq!(last["output_tokens"], 7);
        assert_eq!(last["total_tokens"], total, "{reported:?} {downstream:?}");
        let derived = last["derived"].as_array().unwrap();
        assert_eq!(derived.contains(&json!("total_tokens")), reported.is_none());
        // The gateway total never reaches an Anthropic client.
        let output = String::from_utf8(output).unwrap();
        assert!(!output.contains("x_ck"), "{reported:?} {downstream:?}: {output}");
    }
}
#[test]
fn malformed_truncated_and_post_terminal_responses_never_gain_success() {
    for input in [
        sse(&stream()[..13]),
        b"event: message_start\ndata: {\"type\":\"message_start\"}".to_vec(),
        b"data: {\"type\":\"message_start\",\"type\":\"message_stop\"}\n\n".to_vec(),
        b"data: \xff\n\n".to_vec(),
    ] {
        let mut mapped = Mapped::new();
        let mut ingress = ck_provider::codec::anthropic::response::Ingress::new(
            &mut mapped.writer,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Streaming,
            1024 * 1024,
        )
        .unwrap();
        let result = ingress.advance(&mut mapped.writer, &input);
        assert!(result.is_err() || ingress.finish(&mut mapped.writer).is_err());
        let raw = mapped.output(&mapped.writer);
        let raw = std::str::from_utf8(&raw).unwrap();
        assert!(raw.contains("event: x_ck.error\n"));
        assert!(!raw.contains("event: x_ck.done\n"));
    }
}
#[test]
fn invalid_late_request_and_foreign_replay_cannot_cross_fence() {
    for input in [
        br#"{"model":"m","max_tokens":10,"messages":[{"role":"user","content":"ok"}],"temperature":"bad"}"#.as_slice(),
        br#"{"model":"m","max_tokens":10,"messages":[{"role":"user","content":"ok"}],"model":"dup"}"#,
        b"{\"model\":\"\xff\"}",
    ] {
        let mut mapped = Mapped::new();
        let mut ingress = anthropic::request::Ingress::new(
            &mut mapped.writer,
            &mapped.store,
            identity(Direction::Request),
            Operation::Generate,
            1024 * 1024,
        )
        .unwrap();
        let result = ingress.advance(&mut mapped.writer, input);
        assert!(
            result.is_err()
                || ingress
                    .finish(
                        &mut mapped.writer,
                        &ck_provider::codec::anthropic::request::AnthropicCapability::default()
                    )
                    .is_err()
        );
        let raw = mapped.output(&mapped.writer);
        let raw = std::str::from_utf8(&raw).unwrap();
        assert!(!raw.contains("event: x_ck.request.end\n"));
        assert!(raw.contains("event: x_ck.error\n"));
    }
}
#[test]
fn native_image_bytes_mime_and_unknown_source_fields_survive() {
    let input = json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAECAw==","ref":"literal"},"unknown":[0,null]}]}]});
    let (out, canonical) = request(&serde_json::to_vec(&input).unwrap(), Operation::Generate);
    let mut expected = input;
    expected["stream"] = json!(true);
    assert_eq!(out, expected);
    use base64::Engine;
    let decoded: Vec<_> = canonical
        .iter()
        .filter_map(|event| event["bytes"].as_str())
        .flat_map(|value| base64::engine::general_purpose::STANDARD.decode(value).unwrap())
        .collect();
    assert_eq!(decoded, [0, 1, 2, 3]);
    assert!(!canonical.iter().any(|v| v["value"] == "AAECAw=="));
}

#[test]
fn buffered_native_body_preserves_unknowns_without_duplicate_finish_fields() {
    let body = json!({"id":"m1","model":"claude","type":"message","role":"assistant","content":[{"type":"text","text":"hello","citations":[],"vendor":{"x":null}}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2},"unknown":{"nested":[null,false]}});
    let input = serde_json::to_vec(&body).unwrap();
    let (output, canonical) = response(
        &input,
        BodyMode::Buffered,
        BodyMode::Buffered,
        Operation::Generate,
        input.len(),
    );
    assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), body);
    let finish = canonical
        .iter()
        .find(|v| v["choices"][0]["finish_reason"] == "stop")
        .unwrap();
    assert!(
        finish["x_ck"]["original"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["pointer"] != "/content")
    );
}

#[test]
fn whole_request_preserves_signed_tool_history() {
    let input = json!({"model":"m","max_tokens":20,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"reason","signature":"exact/=="},{"type":"tool_use","id":"c","name":"f","input":{"x":1}},{"type":"text","text":"after"}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"ok"}]}]});
    let raw = serde_json::to_vec(&input).unwrap();
    let (output, _) = request_fragmented(&raw, Operation::Generate, raw.len());
    let mut expected = input;
    expected["stream"] = json!(true);
    assert_eq!(output, expected);
}

#[test]
fn url_images_and_tool_result_media_round_trip() {
    let input = json!({"model":"m","max_tokens":20,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"c","name":"f","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]},{"type":"image","source":{"type":"url","url":"https://example.com/a.png"}}]}]});
    let raw = serde_json::to_vec(&input).unwrap();
    let (output, _) = request(&raw, Operation::Generate);
    let mut expected = input;
    expected["stream"] = json!(true);
    assert_eq!(output, expected);
}

#[test]
fn native_controls_and_colliding_unknowns_remain_distinct() {
    let input = json!({"model":"m","max_tokens":100,"stop_sequences":["done"],"stop":"literal","thinking":{"type":"enabled","budget_tokens":1024},"response_format":{"foreign":true},"parallel_tool_calls":"literal","output_config":{"effort":"high","format":{"type":"json_schema","schema":{"type":"object"}},"future":null},"cache_control":{"type":"ephemeral"},"tools":[{"type":"custom","name":"f","input_schema":{"type":"object"},"cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"assistant","tool_calls":"literal","content":[{"type":"thinking","thinking":"real","text":"shadow","signature":"signed=="}]},{"role":"user","content":[{"type":"image","mime":"literal","source":{"type":"base64","media_type":"image/png","data":"AA==","kind":"literal"}}]}]});
    let raw = serde_json::to_vec(&input).unwrap();
    let (out, canonical) = request_fragmented(&raw, Operation::Generate, raw.len());
    let mut expected = input;
    expected["stream"] = json!(true);
    assert_eq!(out, expected);
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/response_format/json_schema/schema/type" && v["value"] == "object")
    );
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/x_ck/thinking/effort" && v["value"] == "high")
    );
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/x_ck/thinking/budget_tokens" && v["value"] == 1024)
    );
    assert!(
        !canonical
            .iter()
            .any(|v| v["pointer"] == "/messages/0/tool_calls" && v["value"] == "literal")
    );
}

#[test]
fn server_results_share_tool_identity_and_preserve_native_payloads() {
    let body = json!({"id":"msg","model":"m","type":"message","role":"assistant","content":[{"type":"server_tool_use","id":"srv-1","name":"web_search","input":{"query":"x"}},{"type":"web_search_tool_result","tool_use_id":"srv-1","content":[{"type":"web_search_result","url":"https://example.com","title":"x","encrypted_content":"exact=="}]}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":2}});
    let raw = serde_json::to_vec(&body).unwrap();
    let (out, canonical) = response(
        &raw,
        BodyMode::Buffered,
        BodyMode::Buffered,
        Operation::Generate,
        raw.len(),
    );
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), body);
    let call = canonical.iter().find(|v| v["name"] == "web_search").unwrap();
    let result = canonical
        .iter()
        .find(|v| v["value"][0]["encrypted_content"] == "exact==")
        .unwrap();
    assert_eq!(result["x_ck"]["tool_call_id"], call["x_ck"]["tool_call_id"]);
    assert_eq!(result["x_ck"]["source"]["ids"]["tool_use_id"], "srv-1");
}

#[test]
fn chat_choices_select_index_zero_not_the_first_array_element() {
    for downstream in [BodyMode::Buffered, BodyMode::Streaming] {
        let mut mapped = Mapped::new();
        let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
        let mut ingress = codec::chat::response::Ingress::new(
            &mut mapped.writer,
            &mapped.store,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Buffered,
            1024 * 1024,
        )
        .unwrap();
        let mut egress = anthropic::egress::Egress::new(
            &mut mapped.writer,
            identity(Direction::Response),
            Operation::Generate,
            downstream,
            |_| {},
        )
        .unwrap();
        ingress.advance(&mut mapped.writer, br#"{"id":"response","model":"m","choices":[{"index":1,"message":{"role":"assistant","content":"discard"},"finish_reason":"length"},{"index":0,"message":{"role":"assistant","content":"selected"},"finish_reason":"stop"}]}"#).unwrap();
        ingress.finish(&mut mapped.writer).unwrap();
        let mut output = Vec::new();
        while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
            egress
                .advance(&mut mapped.writer, lease, |part| {
                    output.extend_from_slice(&bytes(&part));
                    Ok(())
                })
                .unwrap();
        }
        egress.finish().unwrap();
        if downstream == BodyMode::Buffered {
            let body: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(body["usage"], json!({"input_tokens":0,"output_tokens":0}));
            assert_eq!(body["content"], json!([{"type":"text","text":"selected"}]));
            assert_eq!(body["stop_reason"], "end_turn");
            assert_eq!(body.get("stop_sequence"), Some(&Value::Null));
        } else {
            let rows = events(&output);
            assert!(rows.iter().any(|v| v["delta"]["text"] == "selected"));
            assert!(rows.iter().any(|v| v["delta"]["stop_reason"] == "end_turn"));
            let finish = rows.iter().find(|v| v["delta"]["stop_reason"] == "end_turn").unwrap();
            assert_eq!(finish["usage"], json!({"output_tokens":0}));
            assert_eq!(finish["delta"].get("stop_sequence"), Some(&Value::Null));
            assert!(rows.iter().all(|v| v["delta"]["text"] != "discard"));
        }
    }
}

#[test]
fn native_stop_sequences_survive_every_delivery_mode() {
    for (reason, sequence) in [("end_turn", Value::Null), ("stop_sequence", json!("END"))] {
        let body = json!({"id":"m","type":"message","role":"assistant","model":"claude","content":[],
            "stop_reason":reason,"stop_sequence":sequence,"usage":{"input_tokens":1,"output_tokens":0}});
        let streamed = sse(&[
            json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant",
                "model":"claude","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":sequence},"usage":{"output_tokens":0}}),
            json!({"type":"message_stop"}),
        ]);
        for (upstream, input) in [
            (BodyMode::Buffered, serde_json::to_vec(&body).unwrap()),
            (BodyMode::Streaming, streamed),
        ] {
            for downstream in [BodyMode::Buffered, BodyMode::Streaming] {
                let (output, _) = response(&input, upstream, downstream, Operation::Generate, 7);
                let finish: Value = if downstream == BodyMode::Buffered {
                    serde_json::from_slice(&output).unwrap()
                } else {
                    events(&output)
                        .into_iter()
                        .find(|v| v["type"] == "message_delta")
                        .unwrap()["delta"]
                        .clone()
                };
                assert_eq!(finish["stop_reason"], reason);
                assert_eq!(finish.get("stop_sequence"), Some(&sequence));
            }
        }
    }
}
/// The last canonical usage snapshot of `rows` streamed through the ingress.
fn final_usage(rows: &[Value]) -> Value {
    let (_, canonical) = response(
        &sse(rows),
        BodyMode::Streaming,
        BodyMode::Buffered,
        Operation::Generate,
        7,
    );
    canonical.iter().rev().find_map(|v| v.get("usage")).unwrap().clone()
}
#[test]
fn a_later_zero_never_erases_a_count_reported_earlier() {
    // Per count, a later 0 keeps an earlier positive value.
    let mut rows = stream();
    rows[0]["message"]["usage"] = json!({"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":3,
        "cache_creation_input_tokens":2,"cache_creation":{"ephemeral_5m_input_tokens":2},
        "output_tokens_details":{"thinking_tokens":4}});
    rows[12]["usage"] = json!({"input_tokens":0,"output_tokens":7,"cache_read_input_tokens":0,
        "cache_creation_input_tokens":0,"output_tokens_details":{"thinking_tokens":0}});
    let usage = final_usage(&rows);
    assert_eq!(usage["input_uncached_tokens"], 5);
    assert_eq!(usage["cache_read_tokens"], 3);
    assert_eq!(usage["cache_write_tokens"], 2);
    assert_eq!(usage["input_tokens"], 10);
    assert_eq!(usage["output_tokens"], 7);
    assert_eq!(usage["reasoning_tokens"], 4);
    assert_eq!(usage["total_tokens"], 17);
    // The TTL split the update leaves out stays; the native usage is what the upstream sent.
    assert_eq!(usage["cache_write_by_ttl"], json!({"300": 2}));
    assert_eq!(usage["native"]["value"]["input_tokens"], 0);
    // A TTL split the update states, even 0, is taken as stated (`cache_creation_5m.or(..)`).
    rows[12]["usage"]["cache_creation"] = json!({"ephemeral_5m_input_tokens":0});
    assert_eq!(final_usage(&rows)["cache_write_by_ttl"], json!({"300": 0}));
    // A later positive count still replaces the earlier one.
    rows[12]["usage"]["input_tokens"] = json!(6);
    assert_eq!(final_usage(&rows)["input_uncached_tokens"], 6);
}
#[test]
fn first_party_streams_report_the_same_counts_under_the_merge() {
    // Anthropic's own streams repeat cumulative counts, so keeping earlier positives changes
    // nothing: the final snapshot is the last `message_delta`'s counts.
    for capture in [
        include_str!("fixtures/live/a1b_chat_stream.sse"),
        include_str!("fixtures/live/a2_tools_t1_stream.sse"),
        include_str!("fixtures/live/b3_think_stream.sse"),
    ] {
        let (_, canonical) = response(
            capture.as_bytes(),
            BodyMode::Streaming,
            BodyMode::Buffered,
            Operation::Generate,
            11,
        );
        let usage = canonical.iter().rev().find_map(|v| v.get("usage")).unwrap();
        let last: Value = capture
            .lines()
            .rev()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str::<Value>(data).unwrap())
            .find(|row| row["type"] == "message_delta")
            .unwrap()["usage"]
            .clone();
        let count = |key: &str| last[key].as_u64().unwrap();
        let input = count("input_tokens") + count("cache_read_input_tokens") + count("cache_creation_input_tokens");
        assert_eq!(usage["input_tokens"], input);
        assert_eq!(usage["output_tokens"], count("output_tokens"));
        assert_eq!(usage["total_tokens"], input + count("output_tokens"));
    }
}
#[test]
fn message_stop_without_a_stop_reason_completes_the_message() {
    // No usage is made up for such a stream.
    let mut rows = stream();
    rows.remove(12);
    rows[0]["message"].as_object_mut().unwrap().remove("usage");
    let (output, canonical) = response(
        &sse(&rows),
        BodyMode::Streaming,
        BodyMode::Buffered,
        Operation::Generate,
        5,
    );
    let body: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["content"].as_array().unwrap().len(), 3);
    assert!(canonical.iter().all(|v| v.get("usage").is_none()));
    let finish = canonical
        .iter()
        .find(|v| v["choices"][0]["finish_reason"].is_string())
        .unwrap();
    assert_eq!(finish["choices"][0]["finish_reason"], "stop");
    assert!(finish["x_ck"].get("native_finish_reason").is_none());
    // A `message_delta` without a stop reason changes nothing; an open block still cuts it.
    let mut late = rows.clone();
    late.insert(
        12,
        json!({"type":"message_delta","delta":{},"usage":{"output_tokens":3}}),
    );
    let (output, _) = response(
        &sse(&late),
        BodyMode::Streaming,
        BodyMode::Buffered,
        Operation::Generate,
        5,
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap()["stop_reason"],
        "end_turn"
    );
    let mut open = rows.clone();
    open.remove(11);
    // Without a `message_start` (only a heartbeat before it) there is no message to complete.
    let unstarted = vec![json!({"type":"ping"}), json!({"type":"message_stop"})];
    for cut in [open, unstarted] {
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
            .advance(&mut mapped.writer, &sse(&cut))
            .and_then(|()| ingress.finish(&mut mapped.writer));
        assert!(matches!(result, Err(codec::Error::Truncated)), "{result:?}");
    }
}

#[test]
fn count_tokens_keeps_content_documents() {
    let input = json!({"model":"m","messages":[{"role":"user","content":[
        {"type":"document","source":{"type":"content","content":[
            {"type":"text","text":"count me"},
            {"type":"image","source":{"type":"url","url":"https://example.org/img.png"}}]}},
        {"type":"document","source":{"type":"content","content":"and me"}}
    ]}]});
    let (out, _) = request(&serde_json::to_vec(&input).unwrap(), Operation::CountTokens);
    assert_eq!(out["messages"], input["messages"]);
}
