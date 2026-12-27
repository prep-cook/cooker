use super::*;

/// Responses `top_logprobs` is the canonical root member Chat uses, so each destination judges
/// it: Gemini and Anthropic have no form for it, Chat takes it only beside `logprobs: true`,
/// which a Responses request has no member for, and Responses takes the integer as it is.
#[test]
fn responses_top_logprobs_is_judged_by_each_destination() {
    let input = json!({"model":"gpt-x","input":"hi","top_logprobs":3});
    for to in [P::Gemini, P::Anthropic, P::Chat] {
        unsupported(translate(P::Responses, to, &input));
    }
    assert_eq!(
        translate(P::Responses, P::Responses, &input).unwrap(),
        json!({"input":[{"type":"message","role":"user","content":"hi"}],"stream":false,"model":"gpt-x","top_logprobs":3})
    );
}

/// A Chat client's nested allowed-tools choice reaches Responses flat; a member Responses has
/// no place for is refused at the fence, not dropped or copied.
#[test]
fn chat_allowed_tools_reach_responses_flat() {
    let request = |allowed: Value| {
        json!({"model":"gpt-x","messages":[{"role":"user","content":"hi"}],
            "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}},
                {"type":"custom","custom":{"name":"c"}}],
            "tool_choice":{"type":"allowed_tools","allowed_tools":allowed}})
    };
    let listed = json!([{"type":"function","function":{"name":"f"}},{"type":"custom","custom":{"name":"c"}}]);
    let out = translate(
        P::Chat,
        P::Responses,
        &request(json!({"mode":"required","tools":listed})),
    )
    .unwrap();
    assert_eq!(
        out["tool_choice"],
        json!({"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"f"},{"type":"custom","name":"c"}]})
    );
    for allowed in [
        json!({"mode":"auto","tools":[{"type":"function","function":{"name":"f","strict":true}}]}),
        json!({"mode":"auto","tools":[{"type":"function","function":{"name":"f"},"extra":1}]}),
        json!({"mode":"auto","tools":[{"type":"function","function":{"name":"f"}}],"extra":1}),
    ] {
        unsupported(translate(P::Chat, P::Responses, &request(allowed)));
    }
    let mut beside = request(json!({"mode":"auto","tools":[{"type":"function","function":{"name":"f"}}]}));
    beside["tool_choice"]["function"] = json!({"name":"f"});
    unsupported(translate(P::Chat, P::Responses, &beside));
}

/// Chat takes `top_logprobs` only beside `logprobs: true`; a Chat client's own pair passes
/// unchanged.
#[test]
fn chat_top_logprobs_needs_logprobs() {
    let input = json!({"model":"gpt-x","messages":[{"role":"user","content":"hi"}],"logprobs":true,"top_logprobs":2});
    let out = translate(P::Chat, P::Chat, &input).unwrap();
    assert_eq!((&out["logprobs"], &out["top_logprobs"]), (&json!(true), &json!(2)));
    for logprobs in [json!({"logprobs":false}), json!({"logprobs":null}), json!({})] {
        let mut input = input.clone();
        input.as_object_mut().unwrap().remove("logprobs");
        input
            .as_object_mut()
            .unwrap()
            .extend(logprobs.as_object().unwrap().clone());
        unsupported(translate(P::Chat, P::Chat, &input));
    }
    let null = json!({"model":"gpt-x","messages":[{"role":"user","content":"hi"}],"top_logprobs":null});
    assert!(translate(P::Chat, P::Chat, &null).is_ok());
}

/// Chat `logprobs` has no Responses member: `true` needs a response translation that does not
/// exist, so it is refused; `false` and null ask for the default and are not written. Responses
/// takes `top_logprobs` alone, so it reaches the upstream without `logprobs`.
#[test]
fn chat_logprobs_are_judged_by_responses() {
    let request = |extra: Value| {
        let mut input = json!({"model":"gpt-x","messages":[{"role":"user","content":"hi"}]});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        input
    };
    unsupported(translate(
        P::Chat,
        P::Responses,
        &request(json!({"logprobs":true,"top_logprobs":2})),
    ));
    for logprobs in [json!(false), Value::Null] {
        let out = translate(P::Chat, P::Responses, &request(json!({"logprobs":logprobs}))).unwrap();
        assert_eq!(out.get("logprobs"), None, "{out}");
    }
    let out = translate(P::Chat, P::Responses, &request(json!({"top_logprobs":2}))).unwrap();
    assert_eq!(out["top_logprobs"], 2);
    assert_eq!(out.get("logprobs"), None, "{out}");
}

#[test]
fn chat_never_invents_a_function_for_a_responses_shell() {
    let shell = json!({"type":"shell","environment":{"type":"local"}});
    let mut body = json!({"model":"m","input":"hello","tools":[shell],"tool_choice":"auto"});
    let chat = translate(P::Responses, P::Chat, &body).unwrap();
    assert!(chat.get("tools").is_none() && chat.get("tool_choice").is_none());
    body["tool_choice"] = json!({"type":"shell"});
    unsupported(translate(P::Responses, P::Chat, &body));
    body["tool_choice"] = json!("auto");
    body["tools"] = json!([shell,{"type":"function","name":"__cpa_local_shell","parameters":{"type":"object"}}]);
    let chat = translate(P::Responses, P::Chat, &body).unwrap();
    assert_eq!(chat["tools"].as_array().unwrap().len(), 1);
    assert_eq!(chat["tools"][0]["function"]["name"], "__cpa_local_shell");
    let history = json!({"model":"m","input":[{"type":"shell_call","call_id":"c","action":{"commands":["pwd"]}},{"type":"shell_call_output","call_id":"c","output":[]}]});
    unsupported(translate(P::Responses, P::Chat, &history));
}
