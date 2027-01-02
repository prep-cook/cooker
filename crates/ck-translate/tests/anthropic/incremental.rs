use crate::{Mapped, Operation, RequestEgress, RequestIngress, Value, anthropic, bytes, codec, events, identity, json};
use codec::event::Direction;

fn ingress(mapped: &mut Mapped) -> anthropic::request::Ingress {
    anthropic::request::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Generate,
        1_000_000,
    )
    .unwrap()
}
fn finish(mapped: &mut Mapped, ingress: &mut anthropic::request::Ingress) -> Value {
    serde_json::from_slice(&upstream(mapped, ingress)).unwrap()
}
/// The body sent upstream, byte for byte.
fn upstream(mapped: &mut Mapped, ingress: &mut anthropic::request::Ingress) -> Vec<u8> {
    let ready = ingress
        .finish(
            &mut mapped.writer,
            &ck_provider::codec::anthropic::request::AnthropicCapability::default(),
        )
        .unwrap();
    let out = ck_provider::codec::anthropic::request::Egress {
        destination: "anthropic",
        upstream_stream: false,
        default_max_tokens: None,
    }
    .encode(&ready, &mut mapped.writer)
    .unwrap();
    bytes(&out)
}
fn assert_prefix(mapped: &Mapped) {
    let output = mapped.output(&mapped.writer);
    let text = std::str::from_utf8(&output).unwrap();
    let values = events(&output);
    assert!(
        values
            .iter()
            .any(|event| event["pointer"] == "/model" && event["value"] == "m")
    );
    assert!(values.iter().any(|event| event["bytes"].is_string()));
    assert!(!text.contains("event: x_ck.request.end\n"));
    assert!(!text.contains("event: x_ck.media.end\n"));
    // Beyond the committed records: the scratch of one held data chunk and a few frames of
    // unconsumed input; the raw payload itself is retired.
    let held = ck_provider::codec::DATA_CHUNK_BYTES.div_ceil(ck_stream::FRAME_BYTES) as u64 + 3;
    assert!(
        u64::from(mapped.store.used_frames()) <= mapped.writer.committed().frame + held,
        "raw payload remains charged: {} frames used, committed end {:?}",
        mapped.store.used_frames(),
        mapped.writer.committed()
    );
}

#[test]
fn unfinished_text_retires_raw_payload_and_preserves_late_system_order() {
    let mut mapped = Mapped::new();
    let mut input = ingress(&mut mapped);
    let prefix = format!(
        r#"{{"model":"m","max_tokens":10,"messages":[{{"role":"user","content":"{}"#,
        "a".repeat(80_000)
    );
    input.advance(&mut mapped.writer, prefix.as_bytes()).unwrap();
    assert_prefix(&mapped);
    for fragment in [b"\\uD83D".as_slice(), b"\\uDE80", b"\\n", b"\xc3", b"\xa9"] {
        input.advance(&mut mapped.writer, fragment).unwrap();
    }
    input.advance(&mut mapped.writer, br#""}],"system":"late"}"#).unwrap();
    let output = finish(&mut mapped, &mut input);
    assert_eq!(output["system"], "late");
    assert_eq!(output["messages"][0]["content"], format!("{}🚀\né", "a".repeat(80_000)));
    let mut pointers = std::collections::HashSet::new();
    for event in events(&mapped.output(&mapped.writer)) {
        if let Some(pointer) = event["pointer"].as_str() {
            assert!(pointers.insert(pointer.to_owned()), "duplicate {pointer}");
        }
    }
}

#[test]
fn unfinished_base64_publishes_decoded_bytes_and_keeps_one_lifetime() {
    use base64::Engine;
    let payload = vec![173u8; 80_003];
    let encoded = base64::engine::general_purpose::STANDARD.encode(&payload);
    let mut mapped = Mapped::new();
    let mut input = ingress(&mut mapped);
    let prefix = format!(
        r#"{{"model":"m","max_tokens":10,"messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{encoded}"#
    );
    input.advance(&mut mapped.writer, prefix.as_bytes()).unwrap();
    assert_prefix(&mapped);
    input
        .advance(&mut mapped.writer, br#"","ref":"literal"}}]}]}"#)
        .unwrap();
    let output = finish(&mut mapped, &mut input);
    assert_eq!(output["messages"][0]["content"][0]["source"]["data"], encoded);
    assert_eq!(output["messages"][0]["content"][0]["source"]["ref"], "literal");
    let output = mapped.output(&mapped.writer);
    let text = std::str::from_utf8(&output).unwrap();
    assert_eq!(text.matches("event: x_ck.media.start\n").count(), 1);
    assert_eq!(text.matches("event: x_ck.media.end\n").count(), 1);
    let decoded: Vec<_> = events(&output)
        .iter()
        .filter_map(|e| e["bytes"].as_str())
        .flat_map(|s| base64::engine::general_purpose::STANDARD.decode(s).unwrap())
        .collect();
    assert_eq!(decoded, payload);
}

#[test]
fn buffered_base64_fragment_sets_a_fixed_flush_deadline() {
    let mut mapped = Mapped::new();
    let mut input = ingress(&mut mapped);
    let prefix = r#"{"model":"m","max_tokens":10,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"#;
    input.advance(&mut mapped.writer, prefix.as_bytes()).unwrap();
    assert!(input.flush_deadline().is_none(), "first fragment is published at once");
    input.advance(&mut mapped.writer, b"BBBB").unwrap();
    let deadline = input.flush_deadline().expect("buffered fragment needs a deadline");
    input.advance(&mut mapped.writer, b"CCCC").unwrap();
    assert_eq!(
        input.flush_deadline(),
        Some(deadline),
        "later input postponed the deadline"
    );
    let published = mapped.output(&mapped.writer).len();
    input.flush(&mut mapped.writer).unwrap();
    assert!(input.flush_deadline().is_none());
    assert!(
        mapped.output(&mapped.writer).len() > published,
        "flush published nothing"
    );
}

#[test]
fn streamed_prefix_never_authorizes_late_invalid_request() {
    for suffix in [
        r#""}],"tool_choice":{"type":"invalid"}}"#,
        r#""}],"mo\u0064el":"duplicate"}"#,
    ] {
        let mut mapped = Mapped::new();
        let mut input = ingress(&mut mapped);
        let prefix = format!(
            r#"{{"model":"m","max_tokens":10,"messages":[{{"role":"user","content":"{}"#,
            "a".repeat(8192)
        );
        input.advance(&mut mapped.writer, prefix.as_bytes()).unwrap();
        assert_prefix(&mapped);
        let failed = input.advance(&mut mapped.writer, suffix.as_bytes()).is_err()
            || input
                .finish(
                    &mut mapped.writer,
                    &ck_provider::codec::anthropic::request::AnthropicCapability::default(),
                )
                .is_err();
        assert!(failed);
        let output = mapped.output(&mapped.writer);
        let text = std::str::from_utf8(&output).unwrap();
        assert!(text.contains("event: x_ck.error\n"));
        assert!(!text.contains("event: x_ck.request.end\n"));
        assert!(!text.contains("event: x_ck.done\n"));
    }
}

#[test]
fn payload_before_type_and_unknown_lookalikes_keep_logical_values() {
    for source in [
        json!({"data":"AAEC".repeat(3000),"type":"base64","media_type":"image/png"}),
        json!({"data":"plain".repeat(3000),"type":"text","media_type":"text/plain"}),
    ] {
        let input = json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":[{"source":source,"type":"document"}]}],"unknown":{"source":{"data":"AAEC".repeat(3000),"type":"base64"},"type":"image"}});
        let mut mapped = Mapped::new();
        let mut codec = ingress(&mut mapped);
        for chunk in serde_json::to_vec(&input).unwrap().chunks(37) {
            codec.advance(&mut mapped.writer, chunk).unwrap();
        }
        let output = finish(&mut mapped, &mut codec);
        assert_eq!(output["messages"], input["messages"]);
        assert_eq!(output["unknown"], input["unknown"]);
    }
}

#[test]
fn long_signed_history_and_tool_results_survive_incremental_normalization() {
    let input = json!({"model":"m","max_tokens":10,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"a".repeat(9000),"signature":"signed/".repeat(2000)},{"type":"redacted_thinking","data":"opaque==".repeat(2000)},{"type":"tool_use","id":"c","name":"f","input":{"long":"arg".repeat(3000)}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"result".repeat(2000)}]}]});
    let mut mapped = Mapped::new();
    let mut codec = ingress(&mut mapped);
    for chunk in serde_json::to_vec(&input).unwrap().chunks(8192) {
        codec.advance(&mut mapped.writer, chunk).unwrap();
    }
    let output = finish(&mut mapped, &mut codec);
    assert_eq!(output["messages"], input["messages"]);
}

#[test]
fn empty_advance_flushes_idle_payload_without_closing_media() {
    use base64::Engine;
    let mut mapped = Mapped::new();
    let mut input = ingress(&mut mapped);
    input.advance(&mut mapped.writer, br#"{"model":"m","max_tokens":1,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","data":"AAEC"#).unwrap();
    input.advance(&mut mapped.writer, b"AwQF").unwrap();
    input.advance(&mut mapped.writer, b"").unwrap();
    let raw = mapped.output(&mapped.writer);
    let decoded: Vec<_> = events(&raw)
        .iter()
        .filter_map(|event| event["bytes"].as_str())
        .flat_map(|s| base64::engine::general_purpose::STANDARD.decode(s).unwrap())
        .collect();
    assert_eq!(decoded, [0, 1, 2, 3, 4, 5]);
    let raw = std::str::from_utf8(&raw).unwrap();
    assert!(!raw.contains("event: x_ck.media.end\n"));
    assert!(!raw.contains("event: x_ck.request.end\n"));
    input.advance(&mut mapped.writer, br#""}}]}]}"#).unwrap();
    assert_eq!(
        finish(&mut mapped, &mut input)["messages"][0]["content"][0]["source"]["data"],
        "AAECAwQF"
    );
}

#[test]
fn malformed_streamed_tails_never_close_media_successfully() {
    for (prefix, tail) in [
        (br#"{"model":"m","max_tokens":1,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","data":"AAEC"#.as_slice(), br#"A"}}]}]}"#.as_slice()),
        (br#"{"model":"m","max_tokens":1,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","data":"AAEC"#.as_slice(), br#"!"}}]}]}"#.as_slice()),
    ] {
        let mut mapped = Mapped::new();
        let mut input = ingress(&mut mapped);
        input.advance(&mut mapped.writer, prefix).unwrap();
        assert!(input.advance(&mut mapped.writer, tail).is_err());
        let raw = mapped.output(&mapped.writer);
        let raw = std::str::from_utf8(&raw).unwrap();
        assert!(raw.contains("event: x_ck.error\n"));
        assert!(!raw.contains("event: x_ck.media.end\n"));
        assert!(!raw.contains("event: x_ck.request.end\n"));
    }
}

/// Long text is stored as itself, or as base64 where that is shorter than its escapes: either
/// way a record holds whole characters within the record limit and the upstream receives the
/// text unchanged.
#[test]
fn long_text_is_published_as_text_in_bounded_records() {
    use base64::Engine;
    for (text, escaped) in [
        ("plain ".repeat(20_000), true),
        ("\"\\\u{1}\n".repeat(25_000), false),
        ("a\u{e9}\u{4e2d}\u{1f680}\"\t".repeat(9_000), true),
    ] {
        let input =
            json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":[{"type":"text","text":text}]}]});
        let raw = serde_json::to_vec(&input).unwrap();
        for piece in [1_009, raw.len()] {
            let mut mapped = Mapped::new();
            let mut codec = ingress(&mut mapped);
            for chunk in raw.chunks(piece) {
                codec.advance(&mut mapped.writer, chunk).unwrap();
            }
            let output = finish(&mut mapped, &mut codec);
            assert_eq!(output["messages"], input["messages"]);
            let wire = mapped.output(&mapped.writer);
            let largest = std::str::from_utf8(&wire)
                .unwrap()
                .split("event: ")
                .filter(|record| record.starts_with("x_ck.data\n"))
                .map(|record| "event: ".len() + record.len())
                .max();
            assert!(largest.unwrap() <= 50_000, "{largest:?}");
            let events = events(&wire);
            assert!(events.iter().any(|e| e["kind"] == "text" && e["encoding"] == "utf8"));
            let mut stored = String::new();
            for (index, event) in events.iter().filter(|e| e["bytes"].is_string()).enumerate() {
                assert_eq!(event["index"], index);
                assert_eq!(event["offset"], stored.len());
                let data = event["bytes"].as_str().unwrap();
                assert_eq!(event["encoding"].is_null(), escaped);
                if escaped {
                    stored.push_str(data);
                } else {
                    let bytes = base64::engine::general_purpose::STANDARD.decode(data).unwrap();
                    stored.push_str(std::str::from_utf8(&bytes).unwrap());
                }
            }
            assert_eq!(stored, text);
        }
    }
}

/// A later attempt must recover the document wrapper, not just the expanded parts.
#[test]
fn rebuilt_request_keeps_long_text_and_text_documents() {
    let input = json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":[
        {"type":"text","text":"say \"\u{e9}\"\n".repeat(6_000)},
        {"type":"document","source":{"type":"text","media_type":"text/plain","data":"line\n".repeat(9_000)}},
        {"type":"document","context":"notes","citations":{"enabled":true},"source":{"type":"content","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAEC".repeat(3_000)}},
            {"type":"text","text":"word".repeat(3_000),"cache_control":{"type":"ephemeral"}}
        ]}}
    ]}]});
    let mut mapped = Mapped::new();
    let mut codec = ingress(&mut mapped);
    codec
        .advance(&mut mapped.writer, &serde_json::to_vec(&input).unwrap())
        .unwrap();
    let first = finish(&mut mapped, &mut codec);
    drop(codec);
    let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
    let (document, media) = codec::chat::request::read_request(&mut mapped.writer, &mut reader).unwrap();
    let ready = codec::RequestFence::default()
        .end(
            codec::RequestView {
                document: &document,
                media: &media,
                operation: Operation::Generate,
            },
            &codec::anthropic::request::AnthropicCapability::default(),
        )
        .unwrap();
    let output = codec::anthropic::request::Egress {
        destination: "anthropic",
        upstream_stream: false,
        default_max_tokens: None,
    }
    .encode(&ready, &mut mapped.writer)
    .unwrap();
    let output: Value = serde_json::from_slice(&bytes(&output)).unwrap();
    assert_eq!(output, first);
    assert_eq!(output["messages"], input["messages"]);
}

/// The upstream body spells long text one way whatever the client sent and however the records
/// hold it, in a text block and in a text document alike.
#[test]
fn long_text_reaches_the_upstream_in_exact_bytes() {
    let plain = "x".repeat(60);
    let unit = r#"\n\"\u0008\b\\\/\t\r\ud83d\ude80\u00e9"#;
    let text = "\\n\\\"\\u0008\\u0008\\\\/\\t\\r\u{1f680}\u{e9}";
    // With the plain run a record holds text; without it the escapes make it base64.
    for (filler, encoding) in [(plain.as_str(), Value::Null), ("", json!("base64"))] {
        let repeat = |unit: &str| format!("{unit}{filler}").repeat(3_000);
        let sent = repeat(unit);
        let raw = format!(
            r#"{{"model":"m","max_tokens":10,"messages":[{{"role":"user","content":[{{"type":"text","text":"{sent}"}},{{"type":"document","source":{{"type":"text","media_type":"text/plain","data":"{sent}"}}}}]}}]}}"#
        );
        for piece in [1_009, raw.len()] {
            let mut mapped = Mapped::new();
            let mut codec = ingress(&mut mapped);
            for chunk in raw.as_bytes().chunks(piece) {
                codec.advance(&mut mapped.writer, chunk).unwrap();
            }
            let body = String::from_utf8(upstream(&mut mapped, &mut codec)).unwrap();
            let data = events(&mapped.output(&mapped.writer));
            assert!(data.iter().any(|e| e["bytes"].is_string() && e["encoding"] == encoding));
            assert!(body.contains(&format!("\"text\":\"{}\"", repeat(text))));
            assert!(body.contains(&format!("\"data\":\"{}\"", repeat(text))));
        }
    }
}
