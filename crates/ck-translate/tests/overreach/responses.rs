//! What another protocol's request becomes on its way to Responses.
use super::*;

fn anthropic(extra: Value) -> Value {
    let mut body = json!({"model":"m","max_tokens":100,"messages":[{"role":"user","content":"hi"}]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}
fn chat(extra: Value) -> Value {
    let mut body = json!({"model":"m","messages":[{"role":"user","content":"hi"}]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}

#[test]
fn hosted_search_sources_are_requested_for_messages_and_gemini_only() {
    let sources = "web_search_call.action.sources";
    let an = |tool| anthropic(json!({"tools":[tool]}));
    let gm = |tool| json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"tools":[tool]});
    for (protocol, input, include) in [
        (
            P::Anthropic,
            an(json!({"type":"web_search_20250305","name":"web_search"})),
            Some(json!([sources])),
        ),
        (
            P::Anthropic,
            an(json!({"name":"web_search","input_schema":{"type":"object"}})),
            None,
        ),
        (P::Gemini, gm(json!({"googleSearch":{}})), Some(json!([sources]))),
        (P::Gemini, gm(json!({"google_search":{}})), Some(json!([sources]))),
        (P::Gemini, gm(json!({"codeExecution":{}})), None),
        (P::Chat, chat(json!({"web_search_options":{}})), None),
        (
            P::Responses,
            json!({"model":"m","input":"hi","tools":[{"type":"web_search"}]}),
            None,
        ),
        (
            P::Responses,
            json!({"model":"m","input":"hi","tools":[{"type":"web_search"}],"include":["reasoning.encrypted_content",sources]}),
            Some(json!(["reasoning.encrypted_content", sources])),
        ),
    ] {
        let out = translate(protocol, P::Responses, &input).unwrap();
        assert_eq!(out.get("include"), include.as_ref(), "{protocol:?}: {input}");
    }
}

#[test]
fn hints_are_left_out() {
    let plain = translate(P::Anthropic, P::Responses, &anthropic(json!({}))).unwrap();
    for hint in [
        json!({"context_management":{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]}}),
        json!({"stop_sequences":["END"]}),
        json!({"container":"c1"}),
        json!({"service_tier":"standard_only"}),
    ] {
        let out = translate(P::Anthropic, P::Responses, &anthropic(hint.clone())).unwrap();
        assert_eq!(out, plain, "{hint}");
    }
    let plain = translate(P::Chat, P::Responses, &chat(json!({}))).unwrap();
    for hint in [
        json!({"stop":["END"]}),
        json!({"seed":7,"frequency_penalty":0.5,"presence_penalty":0.5,"logit_bias":{"50256":-100}}),
        json!({"n":1,"modalities":["text"]}),
        json!({"stream_options":{"include_usage":true},"stream":false}),
        json!({"prediction":{"type":"content","content":"x"}}),
    ] {
        let out = translate(P::Chat, P::Responses, &chat(hint.clone())).unwrap();
        assert_eq!(out, plain, "{hint}");
    }
    let gemini = |config: Value| json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":config,"safetySettings":[]});
    let out = translate(
        P::Gemini,
        P::Responses,
        &gemini(json!({"topK":40,"topP":0.9,"seed":1,"candidateCount":1,"stopSequences":["x"],"responseMimeType":"text/plain","responseModalities":["TEXT"]})),
    )
    .unwrap();
    assert_eq!(
        out,
        json!({"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"stream":false,"model":"gemini-x","top_p":0.9})
    );
}

/// An answer Responses cannot give, and content it cannot read, stay errors.
#[test]
fn answers_and_content_without_a_form_are_refused() {
    for ask in [
        json!({"n":2}),
        json!({"logprobs":true}),
        json!({"modalities":["text","audio"],"audio":{"voice":"alloy","format":"wav"}}),
    ] {
        unsupported(translate(P::Chat, P::Responses, &chat(ask)));
    }
    let cached = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"cachedContent":"cachedContents/1"});
    unsupported(translate(P::Gemini, P::Responses, &cached));
    let logprobs =
        json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"responseLogprobs":true}});
    unsupported(translate(P::Gemini, P::Responses, &logprobs));
}

#[test]
fn settings_are_translated() {
    let out = translate(P::Chat, P::Responses, &chat(json!({"verbosity":"low"}))).unwrap();
    assert_eq!(out["text"], json!({"verbosity":"low"}));
    assert!(out.get("verbosity").is_none());
    let both = json!({"verbosity":"low","response_format":{"type":"json_object"}});
    let out = translate(P::Chat, P::Responses, &chat(both)).unwrap();
    assert_eq!(out["text"], json!({"format":{"type":"json_object"},"verbosity":"low"}));
    let format = json!({"type":"json_schema","schema":{"type":"object"}});
    let out = translate(
        P::Anthropic,
        P::Responses,
        &anthropic(json!({"output_config":{"format":format}})),
    )
    .unwrap();
    assert_eq!(
        out["text"],
        json!({"format":{"type":"json_schema","schema":{"type":"object"},"name":"response"}})
    );
    for (thinking, reasoning) in [
        (json!({"type":"enabled","budget_tokens":1024}), json!({"effort":"low"})),
        (
            json!({"type":"enabled","budget_tokens":10000}),
            json!({"effort":"high"}),
        ),
        (json!({"type":"disabled"}), json!({"effort":"none"})),
        (json!({"type":"adaptive","display":"omitted"}), Value::Null),
    ] {
        let body =
            json!({"model":"m","max_tokens":20000,"thinking":thinking,"messages":[{"role":"user","content":"hi"}]});
        let out = translate(P::Anthropic, P::Responses, &body).unwrap();
        assert_eq!(out["reasoning"], reasoning, "{body}");
    }
    for (reasoning, expected) in [
        (json!({"max_tokens":2000}), json!({"effort":"medium"})),
        (
            json!({"effort":"low","exclude":true,"summary":"auto"}),
            json!({"effort":"low","summary":"auto"}),
        ),
        (json!({"enabled":false}), json!({"effort":"none"})),
    ] {
        let out = translate(P::Chat, P::Responses, &chat(json!({"reasoning":reasoning}))).unwrap();
        assert_eq!(out["reasoning"], expected, "{out}");
    }
}

/// Thinking of another provider, signed or not, is left out of the history; a turn that held
/// nothing else leaves no empty item.
#[test]
fn foreign_reasoning_is_left_out_of_the_history() {
    let body = anthropic(json!({"messages":[
        {"role":"user","content":"a"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"hm","signature":""},{"type":"text","text":"b"}]},
        {"role":"user","content":"c"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"hm","signature":"c2ln"},{"type":"redacted_thinking","data":"eA=="}]},
        {"role":"user","content":"d"}]}));
    let out = translate(P::Anthropic, P::Responses, &body).unwrap();
    assert_eq!(
        out["input"],
        json!([
            {"type":"message","role":"user","content":"a"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"b"}]},
            {"type":"message","role":"user","content":"c"},
            {"type":"message","role":"user","content":"d"}])
    );
    let body = json!({"contents":[
        {"role":"user","parts":[{"text":"a"}]},
        {"role":"model","parts":[{"text":"hm","thought":true},{"text":"b","thoughtSignature":"c2ln"}]},
        {"role":"user","parts":[{"text":"c"}]}]});
    let out = translate(P::Gemini, P::Responses, &body).unwrap();
    assert!(items(&out, "reasoning").is_empty(), "{out}");
    assert_eq!(out["input"][1]["content"], json!([{"type":"output_text","text":"b"}]));
}

/// A hosted tool is left out of the list, a client's tool never is, and a choice that forces a
/// missing one is refused.
#[test]
fn hosted_tools_are_left_out() {
    let search = json!({"type":"web_fetch_20250910","name":"web_fetch","max_uses":5});
    let own = json!({"name":"f","description":"d","input_schema":{"type":"object"},"eager_input_streaming":true});
    let tools = |tools: Value, choice: Value| anthropic(json!({"tools":tools,"tool_choice":choice}));
    let out = translate(
        P::Anthropic,
        P::Responses,
        &tools(json!([search, own]), json!({"type":"tool","name":"f"})),
    )
    .unwrap();
    assert_eq!(
        out["tools"],
        json!([{"type":"function","name":"f","description":"d","parameters":{"type":"object"}}])
    );
    assert_eq!(out["tool_choice"], json!({"type":"function","name":"f"}));
    let out = translate(
        P::Anthropic,
        P::Responses,
        &tools(json!([search]), json!({"type":"auto"})),
    )
    .unwrap();
    assert!(out.get("tools").is_none() && out.get("tool_choice").is_none(), "{out}");
    for choice in [json!({"type":"tool","name":"web_fetch"}), json!({"type":"any"})] {
        unsupported(translate(P::Anthropic, P::Responses, &tools(json!([search]), choice)));
    }
}

/// Content without a Responses member goes on as text, in its place.
#[test]
fn content_goes_on_as_text() {
    let body = anthropic(json!({"messages":[
        {"role":"user","content":[
            {"type":"document","title":"T","context":"C","citations":{"enabled":true},"source":{"type":"text","media_type":"text/plain","data":"body"}},
            {"type":"text","text":"read it"}]},
        {"role":"assistant","content":[
            {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"q"}},
            {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"E"}]},
            {"type":"text","text":"found"}]},
        {"role":"user","content":"next"}]}));
    let out = translate(P::Anthropic, P::Responses, &body).unwrap();
    assert_eq!(
        out["input"],
        json!([
            {"type":"message","role":"user","content":[
                {"type":"input_text","text":"T"},{"type":"input_text","text":"C"},
                {"type":"input_text","text":"body"},{"type":"input_text","text":"read it"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"found"}]},
            {"type":"function_call","call_id":"srvtoolu_1","name":"web_search","arguments":"{\"query\":\"q\"}"},
            {"type":"function_call_output","call_id":"srvtoolu_1","output":[
                {"type":"input_text","text":"{\"type\":\"web_search_result\",\"url\":\"https://example.com\",\"title\":\"E\"}"}]},
            {"type":"message","role":"user","content":"next"}])
    );
}

/// A later system message keeps its place.
#[test]
fn a_later_system_message_keeps_its_place() {
    let body = json!({"model":"m","messages":[
        {"role":"system","content":"one"},{"role":"developer","content":"two"},
        {"role":"user","content":"hi"},{"role":"system","content":"three"}]});
    let out = translate(P::Chat, P::Responses, &body).unwrap();
    assert_eq!(
        out["input"],
        json!([
            {"type":"message","role":"system","content":"one"},
            {"type":"message","role":"developer","content":"two"},
            {"type":"message","role":"user","content":"hi"},
            {"type":"message","role":"system","content":"three"}])
    );
}

/// `none` forbids tools that a later step adds, so it stays without any tool.
#[test]
fn a_choice_of_none_stays_without_tools() {
    let search = json!({"type":"web_fetch_20250910","name":"web_fetch"});
    for (from, body) in [
        (P::Chat, chat(json!({"tool_choice":"none"}))),
        (
            P::Anthropic,
            anthropic(json!({"tools":[search],"tool_choice":{"type":"none"}})),
        ),
    ] {
        let out = translate(from, P::Responses, &body).unwrap();
        assert_eq!(out["tool_choice"], json!("none"), "{out}");
        assert!(out.get("tools").is_none(), "{out}");
    }
}

/// Anthropic web search becomes `web_search`, listed and forced by name.
#[test]
fn anthropic_web_search_is_the_web_search_tool() {
    let location = json!({"type":"approximate","country":"NO"});
    for kind in ["web_search_20250305", "web_search_20260209"] {
        let search = json!({"type":kind,"name":"web_search","max_uses":5,
            "allowed_domains":["example.com"],"user_location":location});
        for (choice, expected) in [
            (json!({"type":"tool","name":"web_search"}), json!({"type":"web_search"})),
            (json!({"type":"any"}), json!("required")),
        ] {
            let body = anthropic(json!({"tools":[search],"tool_choice":choice}));
            let out = translate(P::Anthropic, P::Responses, &body).unwrap();
            assert_eq!(
                out["tools"],
                json!([{"type":"web_search","filters":{"allowed_domains":["example.com"]},
                    "user_location":location}])
            );
            assert_eq!(out["tool_choice"], expected);
        }
    }
    let search = json!({"type":"web_search_20250305","name":"web_search","blocked_domains":["example.com"]});
    let out = translate(P::Anthropic, P::Responses, &anthropic(json!({"tools":[search]}))).unwrap();
    assert_eq!(
        out["tools"],
        json!([{"type":"web_search","filters":{"blocked_domains":["example.com"]}}])
    );
}

/// Gemini's allowed function names keep the calls to them also where ingress leaves them native.
#[test]
fn gemini_allowed_functions_restrict_the_calls() {
    let body = |mode: &str, names: Value, extra: bool| {
        let mut calling = json!({"mode":mode,"allowedFunctionNames":names});
        if extra {
            calling["streamFunctionCallArguments"] = json!(true);
        }
        json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
            "tools":[{"functionDeclarations":[{"name":"f"},{"name":"g"}]}],
            "toolConfig":{"functionCallingConfig":calling}})
    };
    for (mode, extra, expected) in [("VALIDATED", false, "auto"), ("ANY", true, "required")] {
        let out = translate(P::Gemini, P::Responses, &body(mode, json!(["f"]), extra)).unwrap();
        assert_eq!(
            out["tool_choice"],
            json!({"type":"allowed_tools","mode":expected,"tools":[{"type":"function","name":"f"}]})
        );
    }
    for (mode, expected) in [("NONE", "none"), ("ANY", "required")] {
        let out = translate(P::Gemini, P::Responses, &body(mode, json!([]), true)).unwrap();
        assert_eq!(out["tool_choice"], expected);
    }
    unsupported(translate(
        P::Gemini,
        P::Responses,
        &body("VALIDATED", json!(["missing"]), false),
    ));
}

#[test]
fn explicit_gemini_plain_text_is_only_a_native_option() {
    use codec::{Operation, RequestEgress, RequestIngress};
    let input = gm_json(json!({"responseMimeType":"text/plain"}));
    for to in [P::Chat, P::Anthropic, P::Responses] {
        let out = translate(P::Gemini, to, &input).unwrap();
        assert_eq!(out, translate(P::Gemini, to, &gm_json(json!({}))).unwrap());
        unsupported(translate(
            P::Gemini,
            to,
            &gm_json(json!({"responseMimeType":"text/plain","responseJsonSchema":{}})),
        ));
    }
    let native = translate(P::Gemini, P::Gemini, &input).unwrap();
    assert_eq!(native["generationConfig"]["responseMimeType"], "text/plain");
    let mut m = semantic::Mapped::new();
    let mut ingress =
        gemini::request::Ingress::new(&mut m.writer, &m.store, identity(), Operation::Generate, "m", 1 << 20).unwrap();
    ingress.advance(&mut m.writer, input.to_string().as_bytes()).unwrap();
    let ready = ingress
        .finish(&mut m.writer, &codec::chat::request::GlmCapability)
        .unwrap();
    let body = codec::chat::request::Egress {
        destination: "glm-chat",
        upstream_stream: false,
    }
    .encode(&ready, &mut m.writer)
    .unwrap();
    assert!(
        serde_json::from_slice::<Value>(&bytes(&body))
            .unwrap()
            .get("response_format")
            .is_none()
    );
}

#[test]
fn responses_data_uri_and_plain_sources_do_not_depend_on_the_split() {
    for (kind, key, source, expected) in [
        (
            "input_file",
            "file_data",
            "data:text/plain;charset=utf-8;base64,aGk=",
            "data:text/plain;charset=utf-8;base64,aGk=",
        ),
        (
            "input_image",
            "image_url",
            "DATA:image/png;base64,aGk=",
            "data:image/png;base64,aGk=",
        ),
        (
            "input_image",
            "image_url",
            "https://example.test/image.png",
            "https://example.test/image.png",
        ),
        ("input_file", "file_data", "aGk=", "aGk="),
    ] {
        // Send type first so the incremental parser can recognize the open field.
        let wire = format!(
            r#"{{"model":"m","input":[{{"role":"user","content":[{{"type":"{kind}","{key}":"{source}"}}]}}]}}"#
        );
        for width in [wire.len(), 1, 7] {
            let out = once(P::Responses, P::Responses, &mut wire.as_bytes().chunks(width)).unwrap();
            assert_eq!(out["input"][0]["content"][0][key], expected, "{out}");
        }
    }
    for bad in [
        "DATA:image/png,abc",
        "data:text/plain;base64",
        "data:image/png;base64,!",
    ] {
        let wire = format!(
            r#"{{"model":"m","input":[{{"role":"user","content":[{{"type":"input_image","image_url":"{bad}"}}]}}]}}"#
        );
        for width in [wire.len(), 1] {
            assert!(once(P::Responses, P::Responses, &mut wire.as_bytes().chunks(width)).is_err());
        }
    }
}

#[test]
fn responses_wire_response_format_cannot_mask_text_format() {
    let body = json!({"model":"m","input":"q","response_format":{"type":"json_object"},"text":{"format":{"type":"json_schema","name":"answer","schema":{"type":"object"}}}});
    let native = translate(P::Responses, P::Responses, &body).unwrap();
    assert_eq!(native["text"], body["text"]);
    assert_eq!(native["response_format"], body["response_format"]);
    let chat = translate(P::Responses, P::Chat, &body).unwrap();
    assert_eq!(chat["response_format"]["json_schema"]["name"], "answer");
}

#[test]
fn long_text_releases_raw_ranges_across_scanner_chunks() {
    use codec::{Operation, RequestIngress};
    fn check(m: &mut semantic::Mapped, mut ingress: impl RequestIngress, raw: &[u8], width: usize) -> Value {
        for chunk in raw.chunks(width) {
            ingress.advance(&mut m.writer, chunk).unwrap();
        }
        // The published text takes 30 frames. Holding its raw input as well would take 60.
        assert!(m.store.used_frames() < 45, "{} frames", m.store.used_frames());
        drive(m, ingress, P::Chat, &mut std::iter::empty()).unwrap()
    }
    let text = "x".repeat(480_000);
    for (protocol, body) in [
        (P::Gemini, json!({"contents":[{"role":"user","parts":[{"text":text}]}]})),
        (
            P::Anthropic,
            json!({"model":"m","max_tokens":50,"messages":[{"role":"user","content":text}]}),
        ),
    ] {
        let raw = serde_json::to_vec(&body).unwrap();
        for width in [raw.len(), 32001] {
            let mut m = semantic::Mapped::new();
            let args = (&mut m.writer, &m.store, identity(), Operation::Generate);
            let out = match protocol {
                P::Gemini => {
                    let ingress = gemini::request::Ingress::new(args.0, args.1, args.2, args.3, "m", 1 << 20).unwrap();
                    check(&mut m, ingress, &raw, width)
                }
                _ => {
                    let ingress = anthropic::request::Ingress::new(args.0, args.1, args.2, args.3, 1 << 20).unwrap();
                    check(&mut m, ingress, &raw, width)
                }
            };
            assert!(out["messages"][0]["content"].to_string().contains(&text));
        }
    }
}
