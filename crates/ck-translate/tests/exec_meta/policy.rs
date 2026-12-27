use super::*;

fn with_options(protocol: &str, options: &Value) -> Vec<u8> {
    let mut body = match protocol {
        "chat" => json!({"model":"client-model","messages":[{"role":"user","content":"hi"}]}),
        _ => json!({"model":"client-model","input":"hi"}),
    };
    body.as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    serde_json::to_vec(&body).unwrap()
}

async fn sent_body(protocol: &str, body: &[u8]) -> Value {
    answered(sse(), protocol, body).await
}

/// The upload of `body` to an upstream that answers with `sse`.
async fn answered(sse: String, protocol: &str, body: &[u8]) -> Value {
    let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body, 7).await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    json_body(&upstream.captured()[0])
}

async fn sent(protocol: &str, options: Value) -> Value {
    sent_body(protocol, &with_options(protocol, &options)).await
}

async fn preserved(protocol: &str, cases: &[Value]) {
    for options in cases {
        let actual = sent(protocol, options.clone()).await;
        for (key, expected) in options.as_object().unwrap() {
            assert_eq!(&actual[key], expected, "{protocol} {key}: {actual}");
        }
    }
}

fn rejected(protocol: &str, options: Value) {
    assert!(
        fenced(protocol, Operation::Generate, &with_options(protocol, &options)).is_err(),
        "unsupported semantics accepted: {options}"
    );
}

#[tokio::test]
async fn f35_m3() {
    preserved("responses", &[json!({"max_output_tokens":64})]).await;
    for field in ["max_tokens", "max_completion_tokens"] {
        let actual = sent("chat", json!({field:96})).await;
        assert_eq!(actual["max_output_tokens"], 96, "{field}: {actual}");
    }
}

#[tokio::test]
async fn f35_m4() {
    for protocol in ["responses", "chat"] {
        preserved(protocol, &[json!({"temperature":0.25,"top_p":0.75})]).await;
    }
}

#[tokio::test]
async fn f35_m6() {
    preserved(
        "responses",
        &[
            json!({"include":[]}),
            json!({"include":["web_search_call.results","message.input_image.image_url"]}),
            json!({"include":["unsupported_value"]}),
        ],
    )
    .await;
}

#[tokio::test]
async fn f35_m7() {
    for protocol in ["responses", "chat"] {
        preserved(protocol, &[json!({"parallel_tool_calls":false})]).await;
        let function = json!({"name":"lookup","parameters":{"type":"object","properties":{}}});
        let tool = if protocol == "chat" {
            json!({"type":"function","function":function})
        } else {
            json!({"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}})
        };
        let actual = sent(protocol, json!({"parallel_tool_calls":false,"tools":[tool]})).await;
        assert_eq!(actual["parallel_tool_calls"], false);
        assert_eq!(actual["tools"][0]["name"], "lookup");
    }
}

#[tokio::test]
async fn f35_m8() {
    for protocol in ["responses", "chat"] {
        for tier in ["auto", "default", "flex", "scale", "priority"] {
            preserved(protocol, &[json!({"service_tier":tier})]).await;
        }
    }
}

#[tokio::test]
async fn f35_m9() {
    rejected("responses", json!({"truncation":"auto"}));
    preserved("responses", &[json!({"truncation":"disabled"})]).await;
}

#[tokio::test]
async fn f35_m10() {
    for protocol in ["responses", "chat"] {
        preserved(
            protocol,
            &[json!({"prompt_cache_key":"cache-1", "prompt_cache_retention":"24h",
            "safety_identifier":"user-safe", "user":"user-1"})],
        )
        .await;
    }
}

#[test]
fn f35_m14() {
    for options in [
        json!({"n":2}),
        json!({"logprobs":true}),
        json!({"max_output_tokens":64}),
    ] {
        rejected("chat", options);
    }
}

#[tokio::test]
async fn f35_absence_stays_unknown() {
    for protocol in ["responses", "chat"] {
        let actual = sent(protocol, json!({})).await;
        for field in [
            "max_output_tokens",
            "temperature",
            "top_p",
            "include",
            "parallel_tool_calls",
            "service_tier",
            "prompt_cache_retention",
            "safety_identifier",
            "user",
            "reasoning",
        ] {
            assert!(actual.get(field).is_none(), "{protocol} {field}: {actual}");
        }
    }
}

#[tokio::test]
async fn f35_invalid_options_keep_upstream_validation() {
    for options in [
        json!({"temperature":5}),
        json!({"top_p":5}),
        json!({"include":["not_supported"]}),
    ] {
        let body = with_options("responses", &options);
        let reply = Reply::status(
            400,
            "application/json",
            r#"{"error":{"message":"invalid option","type":"invalid_request_error"}}"#,
        );
        let upstream = StreamUpstream::start([reply]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, _, _request) = run(&streams, &exchange, "responses", Operation::Generate, &body, 7).await;
        let error = started.err().expect("upstream validation must remain a refusal");
        assert_eq!(error.status, 400);
        let actual = json_body(&upstream.captured()[0]);
        for (key, value) in options.as_object().unwrap() {
            assert_eq!(&actual[key], value);
        }
    }
}

#[tokio::test]
async fn f35_patch_bridge_preserves_explicit_controls() {
    let options = json!({"tools":[{"type":"custom","name":"apply_patch"}],
        "max_output_tokens":64,"temperature":0.25,"parallel_tool_calls":false,
        "include":[],"service_tier":"flex","prompt_cache_retention":"24h","safety_identifier":"u1"});
    let answer = patch_events(r#"{"input":"*** Begin Patch\n*** End Patch"}"#).concat();
    let actual = answered(answer, "responses", &with_options("responses", &options)).await;
    assert_eq!(actual["tools"][0]["type"], "function");
    assert_eq!(actual["tools"][0]["name"], "apply_patch");
    for (key, value) in options.as_object().unwrap() {
        if key != "tools" {
            assert_eq!(&actual[key], value, "{key}");
        }
    }
}

#[test]
fn f35_meta_extensions_do_not_leak_to_other_destinations() {
    use ck_provider::codec::RequestEgress;
    for destination in ["meta", "responses"] {
        let streams = Streams::new();
        let mut request = streams.request();
        let mut ingress = ck_translate::chat::request::Ingress::new(
            &mut request,
            &streams.store,
            identity(Direction::Request),
            Operation::Generate,
            LIMIT,
        )
        .unwrap();
        let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"prompt_cache_retention":"24h","foreign_provider_field":42}"#;
        let capability = if destination == "meta" {
            fence(&mut ingress, &mut request, body, 7, &MetaCapability).unwrap()
        } else {
            fence(
                &mut ingress,
                &mut request,
                body,
                7,
                &ck_provider::codec::responses::request::ResponsesCapability,
            )
            .unwrap()
        };
        let encoded = ck_provider::codec::responses::request::Egress {
            destination,
            upstream_stream: true,
        }
        .encode(&capability, &mut request)
        .unwrap();
        let actual: Value = serde_json::from_slice(&lease_bytes(&encoded)).unwrap();
        assert_eq!(
            actual.get("prompt_cache_retention"),
            (destination == "meta").then_some(&json!("24h"))
        );
        assert!(actual.get("foreign_provider_field").is_none());
    }
}

#[tokio::test]
async fn f35_foreign_clients_keep_explicit_controls_without_reasoning_defaults() {
    for (protocol, body) in [
        (
            "anthropic",
            json!({"model":"m","messages":[{"role":"user","content":"hi"}],
            "max_tokens":96,"temperature":0.25,"top_p":0.75}),
        ),
        (
            "gemini",
            json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
            "generationConfig":{"maxOutputTokens":96,"temperature":0.25,"topP":0.75}}),
        ),
    ] {
        let actual = sent_body(protocol, &serde_json::to_vec(&body).unwrap()).await;
        assert_eq!(actual["max_output_tokens"], 96, "{protocol}");
        assert_eq!(actual["temperature"], 0.25, "{protocol}");
        assert_eq!(actual["top_p"], 0.75, "{protocol}");
        assert!(actual.get("reasoning").is_none(), "{protocol}: {actual}");
    }
}

#[tokio::test]
async fn f35_legal_chat_controls() {
    let actual = sent("chat", json!({"n":1,"logprobs":false,"max_completion_tokens":64})).await;
    assert_eq!(actual["max_output_tokens"], 64);
    assert_eq!(actual["input"][0]["content"][0]["text"], "hi");
    assert!(actual.get("n").is_none());
    assert!(actual.get("logprobs").is_none());
}

#[test]
fn f35_a_single_choice_passes_the_responses_capability() {
    let streams = Streams::new();
    let mut request = streams.request();
    let mut ingress = ck_translate::chat::request::Ingress::new(
        &mut request,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        LIMIT,
    )
    .unwrap();
    let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"n":1,"logprobs":false}"#;
    assert!(
        fence(
            &mut ingress,
            &mut request,
            body,
            7,
            &ck_provider::codec::responses::request::ResponsesCapability
        )
        .is_ok()
    );
}
