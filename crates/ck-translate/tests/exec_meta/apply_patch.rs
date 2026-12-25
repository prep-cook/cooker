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

/// The `apply_patch` fence reads only the carriers the old bridge rewrites: the object a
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

/// Every carrier of the custom tool needs the bridge: a Responses client's request passes the
/// fence for it, a Chat client's keeps the old route.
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

/// The output items of a Responses answer, buffered or streamed.
fn answered(text: &[u8]) -> Vec<Value> {
    let completed = match serde_json::from_slice::<Value>(text) {
        Ok(response) => response,
        Err(_) => (text.split(|b| *b == b'\n'))
            .filter_map(|line| line.strip_prefix(b"data: "))
            .filter_map(|data| serde_json::from_slice::<Value>(data).ok())
            .find(|event| event["type"] == "response.completed")
            .map(|event| event["response"].clone())
            .unwrap_or_else(|| panic!("no completion: {}", String::from_utf8_lossy(text))),
    };
    completed["output"].as_array().cloned().unwrap_or_default()
}

/// A Responses client's custom `apply_patch` reaches Meta as the old path sent it, the JSON
/// function Meta takes, and the answer comes back with the old path's items, the call as the
/// custom tool: declared at the top level or in a namespace, in a continuation that replays an
/// earlier call (as a `previous_response_id` turn is expanded), and with the call's name only
/// in its later events.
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
            let upstream = StreamUpstream::start([Reply::sse(sse.clone()), Reply::sse(sse.clone())]).await;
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
            let new = egress(&streams, "responses", &mut out, id, BodyMode::Buffered).await;
            let old = old_path(&exchange, body.as_bytes(), stream).await;
            let captured = upstream.captured();
            let sent = json_body(&captured[0]);
            assert_eq!(sent, json_body(&captured[1]), "{case} stream {stream}");
            let declared = &sent["tools"][0];
            let declared = declared["tools"].get(0).unwrap_or(declared);
            assert_eq!(declared["type"], "function", "{case}: {sent}");
            let (new, old) = (answered(new.as_bytes()), answered(&old));
            let kinds = |items: &[Value]| items.iter().map(|i| i["type"].clone()).collect::<Vec<_>>();
            assert_eq!(
                kinds(&new),
                ["message", "custom_tool_call"],
                "{case} stream {stream}: {new:?}"
            );
            assert_eq!(kinds(&new), kinds(&old), "{case} stream {stream}: {old:?}");
            let call = |items: &[Value]| {
                let call = &items[1];
                (call["name"].clone(), call["call_id"].clone(), call["input"].clone())
            };
            assert_eq!(call(&new), call(&old), "{case} stream {stream}");
            assert_eq!(call(&new).2, patch, "{case} stream {stream}");
        }
    }
}

/// The Chat pair used to fall back to the old arm for this freeform tool. The bridge
/// writes the same function request, then restores the tool's original client kind.
#[tokio::test]
async fn chat_apply_patch_uses_the_contract_bridge_and_keeps_function_precedence() {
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
        let mut body =
            serde_json::json!({"model":"client-model","messages":[{"role":"user","content":"patch it"}],"tools":tools});
        let chat = body.to_string();
        // The historical pair vectors spell a custom declaration flat; the Chat
        // codec takes the native nested `custom` field. Replay the same declaration.
        for tool in body["tools"].as_array_mut().unwrap() {
            if let Some(fields) = tool.as_object_mut().unwrap().remove("custom") {
                tool.as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
            }
        }
        let old_chat = body.to_string();
        let upstream = StreamUpstream::start([Reply::sse(events.clone()), Reply::sse(events.clone())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, chat.as_bytes(), 9).await;
        let (outcome, _, mut published) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        let new = egress(&streams, "chat", &mut published, id, BodyMode::Buffered).await;
        let old = old_path_from(&exchange, old_chat.as_bytes(), false, Format::OpenAI).await;
        let captured = upstream.captured();
        let sent = json_body(&captured[0]);
        assert_eq!(sent["tools"], json_body(&captured[1])["tools"]);
        let new: Value = serde_json::from_str(&new).unwrap();
        let old: Value = serde_json::from_slice(&old).unwrap();
        let call = &new["choices"][0]["message"]["tool_calls"][0];
        let want = &old["choices"][0]["message"]["tool_calls"][0];
        let kind = if keeps_function { "function" } else { "custom" };
        assert_eq!(call["type"], kind);
        assert_eq!(call["id"], want["id"]);
        assert_eq!(want["type"], "function");
        assert_eq!(call[kind]["name"], want["function"]["name"]);
        if keeps_function {
            assert_eq!(call[kind], want[kind]);
        } else {
            // The old Chat pair represents freeform calls with wrapped JSON arguments;
            // the Chat codec preserves the custom kind declared by the client.
            let arguments: Value = serde_json::from_str(want["function"]["arguments"].as_str().unwrap()).unwrap();
            assert_eq!(call[kind]["input"], arguments["input"]);
            assert_eq!(call[kind]["input"], patch);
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
