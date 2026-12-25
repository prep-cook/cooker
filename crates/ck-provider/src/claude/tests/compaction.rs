use super::*;

/// One Responses request on a Claude key against a local upstream: the result, the bodies the
/// upstream saw and the usage calls.
async fn compaction_run(
    payload: String,
    original: Option<&str>,
    stream: bool,
    alt: Option<&str>,
) -> (Result<(), ExecError>, Vec<String>, Vec<&'static str>) {
    use axum::response::IntoResponse;
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let router = {
        let seen = seen.clone();
        // A Responses client's upstream always streams.
        axum::Router::new().fallback(move |body: String| {
            seen.lock().unwrap().push(body);
            let events = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_c\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20251001\",\"content\":[],\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}\n\n\
                          event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n\
                          event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
            async move { ([(http::header::CONTENT_TYPE, "text/event-stream")], events).into_response() }
        })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let metadata = serde_json::json!({"type":"claude"}).as_object().unwrap().clone();
    let mut credential = Credential::from_file(Path::new("/fake"), Path::new("/fake/claude.json"), metadata).unwrap();
    credential.attributes.insert("api_key".into(), "key-compaction".into());
    credential.attributes.insert("base_url".into(), base);
    let body = Bytes::from(payload);
    let usage = Arc::new(Usage::default());
    let req = ExecRequest {
        operation: Operation::Generate,
        source_format: Format::OpenAIResponse,
        response_format: Format::OpenAIResponse,
        requested_model: "claude-haiku-4-5-20251001".into(),
        model: "claude-haiku-4-5-20251001".into(),
        original_body: original.map_or_else(|| body.clone(), |o| Bytes::from(o.to_owned())),
        body,
        stream,
        alt: alt.map(str::to_owned),
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: crate::exec::UsageSink::new(usage.clone()),
        request_path: String::new(),
        headers: Default::default(),
        caller: Caller {
            principal: "fake-client".into(),
            source: "x-api-key",
            provider: String::new(),
        },
    };
    let result = match executor.execute(&credential, req, &Config::parse("").unwrap()).await {
        Ok(ExecResponse {
            body: ResponseBody::Stream(events),
            ..
        }) => {
            let _: Vec<_> = events.collect().await;
            Ok(())
        }
        result => result.map(drop),
    };
    let upstream = seen.lock().unwrap().clone();
    (result, upstream, usage.kinds())
}

fn compaction_input(items: &str) -> String {
    format!(r#"{{"model":"claude-haiku-4-5-20251001","stream":false,"input":[{items}]}}"#)
}

const COMPACTION_USER: &str =
    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Check the build next."}]}"#;

/// Messages has no native compaction, so a compaction trigger or `responses/compact` is
/// refused with 400 before any upstream call or usage report, streamed or not; the gateway
/// writes no summary in its place (owner question 7).
#[tokio::test]
async fn responses_compaction_is_refused() {
    let with_trigger = compaction_input(&format!(r#"{COMPACTION_USER},{{"type":"compaction_trigger"}}"#));
    let cases = [
        (compaction_input(COMPACTION_USER), None, Some("responses/compact")),
        (with_trigger.clone(), None, None),
        // Only the original request carries the trigger.
        (compaction_input(COMPACTION_USER), Some(with_trigger.as_str()), None),
    ];
    for (body, original, alt) in cases {
        for stream in [false, true] {
            let (result, upstream, usage) = compaction_run(body.clone(), original, stream, alt).await;
            let error = result.unwrap_err();
            assert_eq!((error.status, error.scope), (400, FailureScope::Request), "{alt:?}");
            assert_eq!(String::from_utf8_lossy(&error.body), super::execute::NO_COMPACT);
            assert!(upstream.is_empty(), "{upstream:?}");
            assert_eq!(usage, ["discard"]);
        }
    }
}

/// Replayed CPA capsules expand into an ordinary turn; broken ones fail with 400 before any
/// upstream call (v8.0.35's claude_executor_compaction_test.go, 2bc236d2).
#[tokio::test]
async fn responses_compaction_capsules_expand() {
    const SUMMARY: &str = "Sealed summary of the build.";
    let sealed = crate::antigravity_compaction::seal(SUMMARY, "claude-haiku-4-5-20251001").unwrap();
    let capsule = format!(r#"{{"type":"compaction","encrypted_content":"{sealed}"}}"#);
    let continue_ = r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}"#;
    let body = compaction_input(&format!("{capsule},{continue_}"));
    let (result, upstream, _) = compaction_run(body, None, false, None).await;
    assert!(result.is_ok());
    assert!(
        upstream[0].contains(SUMMARY) && !upstream[0].contains(r#""type":"compaction""#),
        "{}",
        upstream[0]
    );
    // Go rejects a broken capsule before its usage reporter exists, also when only the
    // original request carries it.
    let broken = r#"{"type":"compaction","encrypted_content":"cpa-ag-compact-v1:not-valid-base64"}"#;
    let plain = compaction_input(continue_);
    let broken = compaction_input(&format!("{broken},{continue_}"));
    for (body, original) in [(broken.clone(), None), (plain, Some(broken.as_str()))] {
        let (result, upstream, usage) = compaction_run(body, original, false, None).await;
        let error = result.unwrap_err();
        assert_eq!(error.status, 400);
        assert!(String::from_utf8_lossy(&error.body).starts_with("invalid compaction capsule: "));
        assert!(upstream.is_empty());
        assert_eq!(usage, ["discard"]);
    }
}
