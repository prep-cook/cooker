use super::*;

/// Two client tools whose Antigravity upstream names overlap the other's client name
/// round-trip to their own names (interactionsToolIdentityMap keys only upstream names).
#[test]
fn antigravity_prefixed_tool_names_round_trip() {
    let original = br#"{"tools":[{"type":"function","name":"external_read_file","parameters":{"type":"object"}},{"type":"function","name":"external_external_read_file","parameters":{"type":"object"}}]}"#;
    let ctx = ResponseCtx {
        model: "gemini-antigravity-1",
        original_request: original,
        translated_request: b"",
        tool_search: false,
    };
    let calls = [
        ("external_external_read_file", "external_read_file"),
        ("external_external_external_read_file", "external_external_read_file"),
    ];
    let body = format!(
        r#"{{"id":"i","status":"completed","model":"gemini-antigravity-1","steps":[{{"type":"function_call","name":"{}","call_id":"c1","arguments":{{}}}},{{"type":"function_call","name":"{}","call_id":"c2","arguments":{{}}}}]}}"#,
        calls[0].0, calls[1].0
    );
    let out = interactions_to_responses_non_stream(&ctx, body.as_bytes()).unwrap();
    let names: Vec<_> = gj::get(&out, "output.#.name")
        .array()
        .iter()
        .map(|n| n.str().into_owned())
        .collect();
    assert_eq!(names, [calls[0].1, calls[1].1], "non-stream");

    for (upstream, client) in calls {
        let mut stream = interactions_to_responses_stream(&ctx);
        let start = format!(
            r#"{{"event_type":"step.start","index":0,"step":{{"type":"function_call","name":"{upstream}","id":"r0"}}}}"#
        );
        let out: Vec<u8> = stream.line(start.as_bytes()).unwrap().concat();
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains(&format!(r#""name":"{client}""#)),
            "stream {upstream}: {text}"
        );
    }
}

/// Go b0db5448's TestInteractionsResponsesGeneratedItemIDsDoNotCollideAcrossResponses:
/// a step without an ID gets `item_<uuid>_<index>`, the same in every event of its
/// response and different in the next response carrying the same events.
#[test]
fn fallback_item_ids_differ_across_responses() {
    const PATCH_REQUEST: &str = r#"{"tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"apply_patch","format":{"type":"grammar","definition":"start: patch"}}]}]}"#;
    let shape = regex::Regex::new("^item_[0-9a-f-]{36}_0$").unwrap();
    let mut seen = HashSet::new();
    for (name, req, step, delta, delta_event) in [
        (
            "reasoning",
            "",
            r#"{"type":"thought"}"#,
            r#"{"type":"thought_summary","text":"thinking"}"#,
            "response.reasoning_summary_text.delta",
        ),
        (
            "message",
            "",
            r#"{"type":"model_output"}"#,
            r#"{"type":"text","text":"ready"}"#,
            "response.output_text.delta",
        ),
        (
            "function",
            "",
            r#"{"type":"function_call","name":"exec_command","arguments":{}}"#,
            r#"{"type":"arguments_delta","arguments":"{\"cmd\":\"pwd\"}"}"#,
            "response.function_call_arguments.delta",
        ),
        (
            "apply_patch",
            PATCH_REQUEST,
            r#"{"type":"function_call","name":"functions__apply_patch"}"#,
            r#"{"type":"arguments_delta","arguments":"{\"input\":\"pq\"}"}"#,
            "response.custom_tool_call_input.delta",
        ),
    ] {
        let ctx = ResponseCtx {
            model: "devin/gpt-6-1-sol",
            original_request: req.as_bytes(),
            translated_request: b"",
            tool_search: false,
        };
        for response in 0..2 {
            let mut stream = interactions_to_responses_stream(&ctx);
            let mut events = vec![];
            for raw in [
                format!(
                    r#"{{"event_type":"interaction.created","interaction":{{"id":"interaction_{name}_{response}"}}}}"#
                ),
                format!(r#"{{"event_type":"step.start","index":0,"step":{step}}}"#),
                format!(r#"{{"event_type":"step.delta","index":0,"delta":{delta}}}"#),
                r#"{"event_type":"step.stop","index":0}"#.to_owned(),
                r#"{"event_type":"interaction.completed","interaction":{"status":"completed"}}"#.to_owned(),
            ] {
                events.extend(stream.line(raw.as_bytes()).unwrap());
            }
            let payload = |kind: &str| -> Vec<u8> {
                events
                    .iter()
                    .find_map(|event| {
                        let data = event.split(|b| *b == b'\n').find_map(|l| l.strip_prefix(b"data: "))?;
                        (*gj::get(data, "type").bytes() == *kind.as_bytes()).then(|| data.to_vec())
                    })
                    .unwrap_or_default()
            };
            let id = gj::get(&payload("response.output_item.added"), "item.id")
                .str()
                .into_owned();
            assert!(shape.is_match(&id), "{name} response {response}: item ID {id:?}");
            assert!(
                seen.insert(id.clone()),
                "{name} response {response}: duplicate item ID {id}"
            );
            for (event, path) in [
                (delta_event, "item_id"),
                ("response.output_item.done", "item.id"),
                ("response.completed", "response.output.0.id"),
            ] {
                assert_eq!(
                    gj::get(&payload(event), path).str(),
                    id,
                    "{name} response {response}: {event}"
                );
            }
        }
    }
}
