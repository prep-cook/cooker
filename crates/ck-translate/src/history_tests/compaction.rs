use super::fixture::{CODEX_A, Rig, Source, To, attempt};
use crate::responses::history::{project, truncate};
use ck_provider::codec::document::Document;
use ck_stream::Writer;
use serde_json::json;

/// A compaction item stands for the history before it: of the stored turns only system
/// messages stay before it, the new input after it stays, and the replay entries of dropped
/// messages go with them. The compaction is found whichever protocol recorded the item type.
#[test]
fn compaction_truncates_the_history_before_it() {
    // (case, protocol recording the item's type, whether the client replayed the item itself)
    let rows = [
        ("Responses item type", "responses", false),
        ("item type another protocol recorded", "anthropic", false),
        ("compaction item the client replayed", "responses", true),
    ];
    let rig = Rig::new();
    for (case, protocol, replayed) in rows {
        let mut stored = json!([
            {"role": "developer", "content": "be brief"},
            {"type": "message", "id": "msg_0", "role": "user", "content": "old"}
        ]);
        let mut turns = vec![(Source::Responses, CODEX_A), (Source::Compaction, CODEX_A)];
        if replayed {
            stored
                .as_array_mut()
                .unwrap()
                .push(json!({"type": "compaction", "encrypted_content": "CMP=="}));
            turns.clear();
        }
        let (mut owner, mut doc, media) = rig.history(stored, &turns, usize::MAX);
        recorded_by(&mut doc, protocol);
        new_input(&mut owner, &mut doc, "new");
        truncate(&mut owner, &mut doc).unwrap();
        // No provenance entry outlives the message it described.
        let x = doc.required(doc.root(), "x_ck").unwrap();
        let mut links = ck_provider::codec::table::Table::new(&mut owner).unwrap();
        for list in ck_provider::codec::provenance::bound_lists(&doc, x)
            .unwrap()
            .into_iter()
            .flatten()
        {
            for entry in doc.children(list).unwrap() {
                if let Some((node, _)) = doc.origin(entry).unwrap() {
                    assert!(
                        ck_provider::codec::provenance::attached(&doc, node, &mut links).unwrap(),
                        "{case}: an orphaned entry"
                    );
                }
            }
        }
        let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
        let input = out["input"].as_array().unwrap();
        assert_eq!(input.len(), 3, "{case}: {out}");
        assert_eq!(input[0], json!({"role": "developer", "content": "be brief"}), "{case}");
        assert_eq!(input[1]["encrypted_content"], json!("CMP=="), "{case}");
        assert_eq!(input[2]["content"], json!("new"), "{case}");
    }
    // The projection does not read Anthropic's signed compaction block: it refuses the
    // block rather than misreading it.
    let (mut owner, mut doc, _) = rig.history(json!("old"), &[], usize::MAX);
    let stored = rig.stored(Source::SignedCompaction, usize::MAX);
    let mut allocator = stored.allocator();
    let mut reader = rig.store.reader(stored.id(), 0).unwrap();
    let answer = ck_provider::codec::event::LocalId::new("resp_test").unwrap();
    let projected = project(&mut owner, &mut doc, &mut allocator, &mut reader, CODEX_A, answer, &[]);
    assert!(
        matches!(projected, Err(ck_provider::codec::Error::Unsupported)),
        "{projected:?}"
    );
}

/// Moves the compaction item's recorded native type to `protocol`'s provenance.
fn recorded_by(doc: &mut Document, protocol: &'static str) {
    let x = doc.required(doc.root(), "x_ck").unwrap();
    let original = doc.required(x, "original").unwrap();
    let entries: Vec<usize> = doc.children(original).unwrap().collect();
    for entry in entries {
        if doc
            .member(entry, "value")
            .unwrap()
            .is_some_and(|v| doc.string_is(v, "compaction").unwrap())
        {
            let field = doc.required(entry, "protocol").unwrap();
            doc.replace(field, ck_provider::codec::document::Value::Text(protocol))
                .unwrap();
        }
    }
}

/// Appends the continuation's new input, as expansion puts it after the stored history.
fn new_input(owner: &mut Writer, doc: &mut Document, text: &str) {
    let message = serde_json::to_vec(&json!({"role": "user", "content": text})).unwrap();
    let lease = ck_provider::codec::encode::scratch(owner, |e| e.bytes(&message)).unwrap();
    let node = doc.import_json(owner, lease).unwrap();
    let messages = doc.required(doc.root(), "messages").unwrap();
    doc.append(messages, node).unwrap();
}

#[test]
fn continuation_republishes_oversized_text_in_both_turns() {
    let rig = Rig::new();
    let old = "old🦀".repeat(41000);
    let new = "new\n".repeat(68000);
    let instructions = "read this".repeat(2000);
    let request = rig.request(json!({"model":"m","input":old,"instructions":"discard"}));
    let response = rig.stored(Source::AnthropicText, 1024);
    let (_owner, doc, media) = rig.expand(
        json!({"model":"m","input":new,"instructions":instructions}),
        &request,
        &response,
        super::CLAUDE_A,
    );
    assert_eq!(media.entries().count(), 2);
    let messages = doc.required(doc.root(), "messages").unwrap();
    let messages: Vec<_> = doc.children(messages).unwrap().collect();
    for (message, expected) in [
        (messages[0], instructions),
        (messages[1], old),
        (*messages.last().unwrap(), new),
    ] {
        let content = doc.required(message, "content").unwrap();
        assert!(doc.string_is(content, &expected).unwrap());
    }
}

#[test]
fn continuation_releases_large_media_after_three_more_turns() {
    let rig = Rig::limits(64 << 20, 4 << 20);
    let used = || (rig.store.used_frames(), rig.store.used_metadata_bytes());
    let before = used();
    {
        let uri = format!("data:image/png;base64,{}", "AAEC".repeat(5 << 20));
        let mut previous = rig.request(json!({"model":"m","input":[{"role":"user","content":[
            {"type":"input_image","image_url":uri}
        ]}]}));
        let mut response = rig.stored(Source::Chat, 1024);
        for _ in 0..3 {
            let (next, doc, media) = rig.expand(json!({"model":"m","input":"again"}), &previous, &response, CODEX_A);
            let image = media.entries().next().unwrap();
            let mut n = 0;
            media
                .raw_bytes(&doc, image.node, |bytes| {
                    for &byte in bytes {
                        assert_eq!(byte, (n % 3) as u8);
                        n += 1;
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(n, 15 << 20);
            previous.finish(ck_stream::Terminal::Gone);
            previous = next;
        }
        previous.finish(ck_stream::Terminal::Gone);
        response.finish(ck_stream::Terminal::Gone);
    }
    assert_eq!(used(), before);
}

#[test]
fn oversized_text_and_tool_media_have_distinct_ids_after_a_call() {
    let rig = Rig::new();
    let text = "x".repeat(270_000);
    let request = rig.request(json!({"model":"m","input":text}));
    let response = rig.stored(Source::LateCall, 1024);
    let result = json!({"type":"function_call_output","call_id":"call_native","output":[
        {"type":"input_image","image_url":format!("data:image/jpeg;base64,{}", "AQID".repeat(4000))},
        {"type":"input_file","file_data":format!("data:application/pdf;base64,{}", "AQUH".repeat(4000)),"filename":"a.pdf"},
        {"type":"input_audio","input_audio":{"data":"Cw0P".repeat(4000),"format":"mp3"}}
    ]});
    let (next, _, _) = rig.expand(
        json!({"model":"m","previous_response_id":"resp_test","input":[result]}),
        &request,
        &response,
        CODEX_A,
    );
    let answer = rig.stored(Source::Chat, 1024);
    let (mut owner, mut doc, media) = rig.expand(json!({"model":"m","input":"again"}), &next, &answer, CODEX_A);
    let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
    assert_eq!(out["input"][0]["content"].as_str().unwrap().len(), text.len());
    assert_eq!(out["input"][2]["output"], result["output"]);

    // Output may arrive before the item type identifies it as a tool result.
    let late = json!({"output":result["output"],"type":"function_call_output","call_id":"call_native"});
    let (mut owner, mut doc, media) = rig.expand(
        json!({"model":"m","previous_response_id":"resp_test","input":[late]}),
        &request,
        &response,
        CODEX_A,
    );
    let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
    assert_eq!(out["input"][2]["output"], result["output"]);
}

#[test]
fn compaction_drops_the_old_picture_but_keeps_the_new_one() {
    let rig = Rig::new();
    let picture = |data: &str| {
        json!({"model":"m","input":[{"role":"user","content":[
            {"type":"input_image","image_url":format!("data:image/png;base64,{data}")}
        ]}]})
    };
    let request = rig.request(picture("AAEC"));
    let response = rig.stored(Source::Compaction, 1024);
    let (mut owner, mut doc, media) = rig.expand(picture("BAU="), &request, &response, CODEX_A);
    assert_eq!(media.entries().count(), 1);
    let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
    assert_eq!(out["input"][0]["type"], "compaction");
    assert_eq!(out["input"][1], picture("BAU=")["input"][0]);
}

#[test]
fn a_full_store_releases_the_partial_media_copy() {
    let rig = Rig::limits(2 << 20, 4 << 20);
    let picture = format!("data:image/png;base64,{}", "AQID".repeat(160_000));
    let request = rig.request(json!({"model":"m","input":[{"role":"user","content":[
        {"type":"input_image","image_url":picture}
    ]}]}));
    let response = rig.stored(Source::Chat, 1024);
    let mut other = rig.store.create().unwrap();
    let held = other.begin_scratch(1 << 20).unwrap();
    let used = || (rig.store.used_frames(), rig.store.used_metadata_bytes());
    let before = used();
    let next = json!({"model":"m","input":"again"});
    let error = rig
        .try_expand(next.clone(), &request, &response, CODEX_A)
        .err()
        .unwrap();
    assert!(
        matches!(error, ck_provider::codec::Error::Storage(ck_stream::Error::StoreFull)),
        "{error:?}"
    );
    assert_eq!(used(), before);
    drop(held);
    rig.expand(next, &request, &response, CODEX_A);
}

#[test]
fn continuation_streams_a_generated_image_under_the_metadata_limit() {
    use ck_provider::codec::{BodyMode, Operation, ResponseIngress, event::Direction, responses::response::Ingress};
    use ck_stream::Terminal;

    let rig = Rig::limits(64 << 20, 4 << 20);
    let used = || (rig.store.used_frames(), rig.store.used_metadata_bytes());
    let before = used();
    {
        let mut request = rig.request(json!({"model":"m","input":"draw"}));
        let mut response = rig.store.create().unwrap();
        let mut ingress = Ingress::new(
            &mut response,
            super::identity(Direction::Response),
            Operation::Generate,
            BodyMode::Buffered,
            16 << 20,
        )
        .unwrap();
        ingress.advance(&mut response, br#"{"id":"resp_1","object":"response","model":"m","status":"completed","output":[{"type":"image_generation_call","id":"img_1","status":"completed","result":""#).unwrap();
        // Each AAEC encodes three bytes. The last two bytes need one padding character.
        const GROUPS: usize = (8 << 20) / 3;
        let chunk = "AAEC".repeat(4096);
        for _ in 0..GROUPS / 4096 {
            ingress.advance(&mut response, chunk.as_bytes()).unwrap();
        }
        let tail = format!("{}AAE=\"}}]}}", "AAEC".repeat(GROUPS % 4096));
        ingress.advance(&mut response, tail.as_bytes()).unwrap();
        ingress.finish(&mut response).unwrap();
        drop(ingress);
        let (mut joined, doc, media) = rig.expand(json!({"model":"m","input":"again"}), &request, &response, CODEX_A);
        let messages = doc.required(doc.root(), "messages").unwrap();
        let message = doc.children(messages).unwrap().nth(1).unwrap();
        let content = doc.required(message, "content").unwrap();
        let part = doc.children(content).unwrap().next().unwrap();
        let item = doc.required(part, "value").unwrap();
        let result = doc.required(item, "result").unwrap();
        let mut n = 0;
        media
            .raw_bytes(&doc, result, |bytes| {
                for &byte in bytes {
                    let expected = if n == GROUPS * 4 + 3 { b'=' } else { b"AAEC"[n % 4] };
                    assert_eq!(byte, expected);
                    n += 1;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(n, (GROUPS + 1) * 4);
        joined.finish(Terminal::Gone);
        request.finish(Terminal::Gone);
        response.finish(Terminal::Gone);
    }
    assert_eq!(used(), before);
}

#[test]
fn buffered_search_results_use_bounded_text_records() {
    use super::fixture::CLAUDE_A;
    use ck_provider::codec::{BodyMode, Operation, ResponseIngress, anthropic::response::Ingress, event::Direction};
    use ck_stream::Terminal;

    let rig = Rig::limits(64 << 20, 1 << 20);
    let used = || (rig.store.used_frames(), rig.store.used_metadata_bytes());
    let before = used();
    {
        let mut request = rig.request(json!({"model":"m","input":"news"}));
        let mut response = rig.store.create().unwrap();
        let mut ingress = Ingress::new(
            &mut response,
            super::identity(Direction::Response),
            Operation::Generate,
            BodyMode::Buffered,
            4 << 20,
        )
        .unwrap();
        ingress
            .advance(
                &mut response,
                br#"{"id":"msg_1","type":"message","model":"m","role":"assistant","content":["#,
            )
            .unwrap();
        let chunk = "abcd".repeat(4096);
        for n in 0..16 {
            let start = format!(
                r#"{{"type":"server_tool_use","id":"srv_{n}","name":"web_search","input":{{"query":"news"}}}},{{"type":"web_search_tool_result","tool_use_id":"srv_{n}","content":[{{"type":"web_search_result","encrypted_content":""#
            );
            ingress.advance(&mut response, start.as_bytes()).unwrap();
            for _ in 0..12 {
                ingress.advance(&mut response, chunk.as_bytes()).unwrap();
            }
            ingress.advance(&mut response, br#""}]},"#).unwrap();
        }
        let end =
            br#"{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2}}"#;
        ingress.advance(&mut response, end).unwrap();
        ingress.finish(&mut response).unwrap();
        drop(ingress);
        let (mut joined, doc, media) = rig.expand(json!({"model":"m","input":"again"}), &request, &response, CLAUDE_A);
        assert_eq!(media.entries().count(), 16);
        let expected = format!(
            r#"[{{"type":"web_search_result","encrypted_content":"{}"}}]"#,
            chunk.repeat(12)
        );
        for payload in media.entries() {
            let mut remaining = expected.as_bytes();
            media
                .raw_bytes(&doc, payload.node, |bytes| {
                    remaining = remaining.strip_prefix(bytes).unwrap();
                    Ok(())
                })
                .unwrap();
            assert!(remaining.is_empty());
        }
        joined.finish(Terminal::Gone);
        request.finish(Terminal::Gone);
        response.finish(Terminal::Gone);
    }
    assert_eq!(used(), before);
}

#[test]
fn search_hit_fields_do_not_consume_request_metadata() {
    use super::fixture::CLAUDE_A;
    use ck_provider::codec::{
        BodyMode, Operation, ResponseIngress,
        anthropic::response::Ingress,
        event::{Direction, LocalId},
    };

    let rig = Rig::new();
    let mut stored = rig.store.create().unwrap();
    let mut ingress = Ingress::new(
        &mut stored,
        super::identity(Direction::Response),
        Operation::Generate,
        BodyMode::Buffered,
        1 << 20,
    )
    .unwrap();
    let reply = json!({"id":"msg_1","type":"message","model":"m","role":"assistant","content":[
        {"type":"server_tool_use","id":"srv","name":"web_search","input":{"query":"news"}},
        {"type":"web_search_tool_result","tool_use_id":"srv","content":vec![json!({"type":"web_search_result","title":"news","url":"u"});1024]},
        {"type":"thinking","thinking":"plan","signature":"signature"},
        {"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2}});
    ingress
        .advance(&mut stored, &serde_json::to_vec(&reply).unwrap())
        .unwrap();
    ingress.finish(&mut stored).unwrap();
    drop(ingress);
    let (mut owner, mut doc, media) = rig.history(json!("news"), &[], usize::MAX);
    let held = owner.reserve_metadata((4 << 20) - (128 << 10)).unwrap();
    let mut allocator = stored.allocator();
    let mut reader = rig.store.reader(stored.id(), 0).unwrap();
    project(
        &mut owner,
        &mut doc,
        &mut allocator,
        &mut reader,
        CLAUDE_A,
        LocalId::new("resp_test").unwrap(),
        &[],
    )
    .unwrap();
    drop(held);
    let out = attempt(&mut owner, &mut doc, &media, CLAUDE_A, To::Anthropic).unwrap();
    assert_eq!(out["messages"][1]["content"], reply["content"]);
}
