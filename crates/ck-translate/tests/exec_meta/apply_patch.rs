use super::*;

/// Freeform `apply_patch` passes the fence for Responses and Chat; Meta still does not compact.
#[test]
fn responses_and_chat_apply_patch_pass_the_fence() {
    let custom = r#"{"type":"custom","name":"NAME","description":"Patch","format":{"type":"grammar","syntax":"lark","definition":"start: x"}}"#;
    let declared = |name: &str| {
        format!(
            r#"{{"model":"m","input":"hi","tools":[{}]}}"#,
            custom.replace("NAME", name)
        )
    };
    let nested = format!(
        r#"{{"model":"m","input":"hi","tools":[{{"type":"namespace","name":"fs","description":"files","tools":[{}]}}]}}"#,
        custom.replace("NAME", "apply_patch")
    );
    let replayed = r#"{"model":"m","input":[{"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"*** Begin Patch"},{"type":"custom_tool_call_output","call_id":"c1","output":"ok"},{"role":"user","content":"next"}]}"#;
    let chat = r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"custom","custom":{"name":"apply_patch"}}]}"#;
    for body in [
        declared("apply_patch"),
        declared(" apply_patch\\n"),
        declared("apply_patches"),
        nested,
        replayed.to_owned(),
    ] {
        assert_eq!(
            fenced("responses", Operation::Generate, body.as_bytes()),
            Ok(()),
            "{body}"
        );
    }
    assert_eq!(fenced("chat", Operation::Generate, chat.as_bytes()), Ok(()));
    let compact = br#"{"model":"m","input":"hi"}"#;
    assert_eq!(
        fenced("responses", Operation::Compact, compact),
        Err("Unsupported".to_owned())
    );
}

/// The `apply_patch` fence reads only the carriers the bridge rewrites: the object a
/// custom patch tool is made of, held as data anywhere else, routes nowhere.
#[test]
fn apply_patch_is_found_only_where_it_is_declared_chosen_or_called() {
    let patch = r#"{"type":"custom","name":"apply_patch"}"#;
    let lookup = r#"{"type":"function","name":"lookup","parameters":{"type":"object","properties":{"q":{"type":"object","default":PATCH}}}}"#
        .replace("PATCH", patch);
    let not_patch = [
        // A function call whose arguments hold the object.
        format!(
            r#"{{"model":"m","input":[{{"type":"function_call","call_id":"c1","name":"lookup","arguments":{}}},{{"type":"function_call_output","call_id":"c1","output":"ok"}}],"tools":[{lookup}]}}"#,
            serde_json::to_string(patch).unwrap()
        ),
        // A schema default.
        format!(r#"{{"model":"m","input":"hi","tools":[{lookup}]}}"#),
        // An unknown request field.
        format!(r#"{{"model":"m","input":"hi","x_extra":{patch}}}"#),
        // A custom tool's own extension member.
        format!(
            r#"{{"model":"m","input":"hi","tools":[{{"type":"custom","name":"lookup","format":{{"type":"text"}},"tools":[{patch}]}}]}}"#
        ),
        // A function tool's, and a named choice's.
        format!(
            r#"{{"model":"m","input":"hi","tools":[{{"type":"function","name":"lookup","parameters":{{}},"children":[{patch}]}}]}}"#
        ),
        format!(
            r#"{{"model":"m","input":"hi","tools":[{{"type":"custom","name":"lookup"}}],"tool_choice":{{"type":"custom","name":"lookup","tools":[{patch}]}}}}"#
        ),
    ];
    for body in &not_patch {
        assert_eq!(
            fenced("responses", Operation::Generate, body.as_bytes()),
            Ok(()),
            "{body}"
        );
    }
}

/// Every carrier of the custom tool needs the bridge, and passes the fence for it.
#[test]
fn apply_patch_carriers_require_the_bridge() {
    let patch = r#"{"type":"custom","name":"apply_patch"}"#;
    let custom = r#"{"type":"custom","name":"apply_patch","description":"Patch","format":{"type":"grammar","syntax":"lark","definition":"start: x"}}"#;
    let real = [
        ("responses", format!(r#"{{"model":"m","input":"hi","tools":[{custom}]}}"#)),
        (
            "responses",
            format!(r#"{{"model":"m","input":"hi","tools":[{{"type":"namespace","name":"fs","description":"files","tools":[{custom}]}}]}}"#),
        ),
        (
            "responses",
            format!(r#"{{"model":"m","input":"hi","tools":[{custom}],"tool_choice":{patch}}}"#),
        ),
        (
            "responses",
            r#"{"model":"m","input":[{"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"*** Begin Patch"},{"type":"custom_tool_call_output","call_id":"c1","output":"ok"},{"role":"user","content":"next"}]}"#.into(),
        ),
        (
            "responses",
            r#"{"model":"m","input":[{"type":"custom_tool_call","call_id":"c1","namespace":"fs","name":"apply_patch","input":"*** Begin Patch"},{"type":"custom_tool_call_output","call_id":"c1","output":"ok"},{"role":"user","content":"next"}]}"#.into(),
        ),
        (
            "chat",
            r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"custom","custom":{"name":"apply_patch"}}]}"#.into(),
        ),
        (
            "responses",
            format!(r#"{{"model":"m","input":[{{"type":"additional_tools","tools":[{custom}]}},{{"role":"user","content":"hi"}}]}}"#),
        ),
        ("responses", format!(r#"{{"model":"m","input":"hi","tool_choice":{patch}}}"#)),
        (
            "responses",
            format!(r#"{{"model":"m","input":"hi","tools":[{{"type":"namespace","name":"fs","children":[{custom}]}}]}}"#),
        ),
        (
            "responses",
            format!(
                r#"{{"model":"m","input":"hi","tools":[{{"type":"function","name":"lookup","parameters":{{}}}}],"tool_choice":{{"type":"allowed_tools","mode":"auto","tools":[{patch}]}}}}"#
            ),
        ),
        (
            "chat",
            r#"{"model":"m","messages":[{"role":"user","content":"hi"},{"role":"assistant","tool_calls":[{"id":"c1","type":"custom","custom":{"name":"apply_patch","input":"*** Begin Patch"}}]},{"role":"tool","tool_call_id":"c1","content":"ok"}]}"#.into(),
        ),
    ];
    for (protocol, body) in &real {
        assert_eq!(
            fenced(protocol, Operation::Generate, body.as_bytes()),
            Ok(()),
            "{protocol}: {body}"
        );
    }
}

/// Asserts `tool` is the JSON function the bridge declares for the custom `apply_patch`.
fn assert_bridged(tool: &Value, case: &str) {
    assert_eq!(tool["type"], "function", "{case}: {tool}");
    assert_eq!(tool["name"], "apply_patch", "{case}: {tool}");
    let description = tool["description"].as_str().unwrap();
    assert!(
        description.contains("whose input field contains the complete patch text"),
        "{case}: {description}"
    );
    assert_eq!(
        tool["parameters"],
        serde_json::json!({
            "type": "object",
            "properties": {"input": {"type": "string", "description": "The complete apply_patch patch text."}},
            "required": ["input"],
            "additionalProperties": false
        }),
        "{case}"
    );
}

/// A Responses client's custom `apply_patch` reaches Meta as the JSON function Meta takes, and
/// the answer comes back with the call as the custom tool: declared at the top level or in a
/// namespace, in a continuation that replays an earlier call (as a `previous_response_id` turn
/// is expanded), and with the call's name only in its later events.
#[tokio::test]
async fn apply_patch_goes_out_as_a_function_and_comes_back_as_the_custom_tool() {
    let custom = r#"{"type":"custom","name":"apply_patch","description":"Patch","format":{"type":"grammar","syntax":"lark","definition":"start: x"}}"#;
    let replayed = r#"{"type":"custom_tool_call","call_id":"c0","name":"apply_patch","input":"*** Begin Patch\n*** End Patch"},{"type":"custom_tool_call_output","call_id":"c0","output":"ok"},"#;
    let patch = "*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch";
    let arguments = serde_json::json!({ "input": patch }).to_string();
    let named = r#""name":"apply_patch""#;
    let events = patch_events(&arguments);
    let added = events
        .iter()
        .position(|e| e.contains("output_item.added") && e.contains(named))
        .unwrap();
    let mut late = events.clone();
    late[added] = late[added].replace(&format!(",{named}"), "");
    let namespaced = events.concat().replace(named, &format!(r#""namespace":"fs",{named}"#));
    for (case, tools, history, sse) in [
        ("declared", custom.to_owned(), "", events.concat()),
        (
            "namespace",
            format!(r#"{{"type":"namespace","name":"fs","description":"files","tools":[{custom}]}}"#),
            "",
            namespaced,
        ),
        ("continuation", custom.to_owned(), replayed, events.concat()),
        ("late name", custom.to_owned(), "", late.concat()),
    ] {
        for stream in [true, false] {
            let body = format!(
                r#"{{"model":"client-model","stream":{stream},"input":[{history}{{"role":"user","content":"patch it"}}],"tools":[{tools}]}}"#
            );
            let upstream = StreamUpstream::start([Reply::sse(sse.clone())]).await;
            let (streams, exchange) = (Streams::new(), exchange(&upstream));
            let (started, id, _request) = run(
                &streams,
                &exchange,
                "responses",
                Operation::Generate,
                body.as_bytes(),
                9,
            )
            .await;
            let (outcome, _, mut out) = finish(&streams, started.unwrap(), id).await;
            outcome.unwrap_or_else(|e| panic!("{case}: {e:?}"));
            let answer = egress(&streams, "responses", &mut out, id, BodyMode::Buffered).await;
            let sent = json_body(&upstream.captured()[0]);
            let declared = &sent["tools"][0];
            assert_bridged(declared["tools"].get(0).unwrap_or(declared), case);
            if !history.is_empty() {
                let call = &sent["input"][0];
                assert_eq!(call["type"], "function_call", "{sent}");
                assert_eq!(call["arguments"], r#"{"input":"*** Begin Patch\n*** End Patch"}"#);
                assert_eq!(sent["input"][1]["type"], "function_call_output", "{sent}");
            }
            let answer: Value = serde_json::from_str(&answer).unwrap();
            let items = answer["output"].as_array().unwrap();
            let kinds: Vec<&Value> = items.iter().map(|item| &item["type"]).collect();
            assert_eq!(
                kinds,
                ["message", "custom_tool_call"],
                "{case} stream {stream}: {items:?}"
            );
            assert_eq!(items[1]["name"], "apply_patch", "{case} stream {stream}");
            assert_eq!(items[1]["call_id"], "call_p", "{case} stream {stream}");
            assert_eq!(items[1]["input"], patch, "{case} stream {stream}");
        }
    }
}

/// The bridge sends a Chat client's freeform tool as the same function, then restores the
/// tool's original client kind. An ordinary function of that name wins over the freeform one.
#[tokio::test]
async fn chat_apply_patch_uses_the_bridge_and_keeps_function_precedence() {
    let patch = "*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch";
    let arguments = serde_json::json!({"input": patch}).to_string();
    let events = patch_events(&arguments).concat();
    let custom = serde_json::json!({"type":"custom","custom":{"name":"apply_patch","description":"Patch"}});
    let ordinary = serde_json::json!({"type":"function","function":{
        "name":"apply_patch","description":"Ordinary function",
        "parameters":{"type":"object","properties":{"input":{"type":"string"}}}
    }});
    for tools in [
        vec![custom.clone()],
        vec![custom.clone(), ordinary.clone()],
        vec![ordinary.clone(), custom],
    ] {
        let keeps_function = tools.len() == 2;
        let chat =
            serde_json::json!({"model":"client-model","messages":[{"role":"user","content":"patch it"}],"tools":tools})
                .to_string();
        let upstream = StreamUpstream::start([Reply::sse(events.clone())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, chat.as_bytes(), 9).await;
        let (outcome, _, mut published) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        let answer = egress(&streams, "chat", &mut published, id, BodyMode::Buffered).await;
        let sent = json_body(&upstream.captured()[0]);
        assert_eq!(sent["tools"].as_array().unwrap().len(), 1, "{sent}");
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let call = &answer["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(call["id"], "call_p");
        if keeps_function {
            assert_eq!(sent["tools"][0]["description"], "Ordinary function");
            assert_eq!(call["type"], "function");
            assert_eq!(
                call["function"],
                serde_json::json!({"name": "apply_patch", "arguments": arguments})
            );
        } else {
            assert_bridged(&sent["tools"][0], "chat");
            assert_eq!(call["type"], "custom");
            assert_eq!(
                call["custom"],
                serde_json::json!({"name": "apply_patch", "input": patch})
            );
        }
    }
}

/// These client protocols have ordinary functions, not Chat's freeform declaration.
/// Naming a normal function `apply_patch` must not activate the response bridge.
#[tokio::test]
async fn anthropic_and_gemini_apply_patch_stays_an_ordinary_function() {
    let patch = "*** Begin Patch\n*** End Patch";
    let arguments = serde_json::json!({"input": patch}).to_string();
    let events = patch_events(&arguments).concat();
    for (protocol, body) in [
        ("anthropic", br#"{"model":"client-model","max_tokens":64,"messages":[{"role":"user","content":"patch"}],"tools":[{"name":"apply_patch","input_schema":{"type":"object","properties":{"input":{"type":"string"}}}}]}"#.as_slice()),
        ("gemini", br#"{"contents":[{"role":"user","parts":[{"text":"patch"}]}],"tools":[{"functionDeclarations":[{"name":"apply_patch","parameters":{"type":"OBJECT","properties":{"input":{"type":"STRING"}}}}]}]}"#.as_slice()),
    ] {
        let upstream = StreamUpstream::start([Reply::sse(events.clone())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body, 9).await;
        let (outcome, _, mut published) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        let sent = json_body(&upstream.captured()[0]);
        let tools = sent["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], "apply_patch");
        assert!(tools[0].get("description").is_none(), "the bridge did not replace the ordinary tool");
        let response = egress(&streams, protocol, &mut published, id, BodyMode::Buffered).await;
        let response: Value = serde_json::from_str(&response).unwrap();
        let (name, input) = if protocol == "anthropic" {
            let tool = response["content"].as_array().unwrap().iter().find(|part| part["type"] == "tool_use").unwrap();
            (&tool["name"], &tool["input"]["input"])
        } else {
            let tool = response["candidates"][0]["content"]["parts"].as_array().unwrap().iter()
                .find_map(|part| part.get("functionCall")).unwrap();
            (&tool["name"], &tool["args"]["input"])
        };
        assert_eq!(name, "apply_patch");
        assert_eq!(input, patch);
    }
}
