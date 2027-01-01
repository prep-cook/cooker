use super::*;

const MODEL: &str = "compatible-model";
const TRANSLATED: [(Format, Operation, &[u8]); 4] = [
    (
        Format::OpenAI,
        Operation::Generate,
        br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#,
    ),
    (
        Format::OpenAIResponse,
        Operation::Generate,
        br#"{"model":"m","input":"hi"}"#,
    ),
    (
        Format::Gemini,
        Operation::Generate,
        br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
    ),
    (
        Format::OpenAIResponse,
        Operation::Compact,
        br#"{"model":"m","input":"hi"}"#,
    ),
];

async fn attempt(
    fixture: &Fixture,
    (format, op, body): (Format, Operation, &[u8]),
) -> codec::Result<Result<Started, ExecError>> {
    let mut request = fixture.streams.request();
    let (store, id) = (&fixture.streams.store, identity(Direction::Request));
    match format {
        Format::OpenAI => {
            let mut ingress = ck_translate::chat::request::Ingress::new(&mut request, store, id, op, LIMIT)?;
            fixture
                .try_start(&mut ingress, &mut request, body)
                .await
                .map(|(started, _)| started)
        }
        Format::OpenAIResponse => {
            let mut ingress = responses::request::Ingress::new(&mut request, store, id, op, LIMIT)?;
            fixture
                .try_start(&mut ingress, &mut request, body)
                .await
                .map(|(started, _)| started)
        }
        Format::Gemini => {
            let mut ingress = gemini::request::Ingress::new(&mut request, store, id, op, MODEL, LIMIT)?;
            fixture
                .try_start(&mut ingress, &mut request, body)
                .await
                .map(|(started, _)| started)
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn translated_requests_without_limits_leave_the_decision_to_compatible_endpoints() {
    let upstream = StreamUpstream::start(TRANSLATED.map(|_| Reply::status(422, "text/plain", "fixture"))).await;
    let compatible = Fixture::new(&upstream, MODEL);
    let mut key = credential("claude", "https://api.anthropic.com", "sk-ant-api03-test");
    key.attributes.insert("proxy_url".into(), "http://127.0.0.1:1".into());
    let official = Fixture::with(key, &upstream.url(), MODEL);
    for (i, case) in TRANSLATED.into_iter().enumerate() {
        assert!(
            matches!(attempt(&official, case).await, Err(codec::Error::MaxTokensRequired)),
            "{case:?}"
        );
        let error = attempt(&compatible, case)
            .await
            .unwrap()
            .err()
            .expect("fixture response");
        assert_eq!(error.status, 422, "{case:?}: {error:?}");
        assert_eq!(upstream.requests(), i + 1);
        let (body, captured) = sent(&upstream);
        assert_eq!(captured.path, "/v1/messages?beta=true");
        assert!(body.get("max_tokens").is_none(), "{body}");
        assert_eq!(body["model"], MODEL);
        assert!(body["messages"][0]["content"].to_string().contains("hi"), "{body}");
        if case.1 == Operation::Compact {
            assert_eq!(body["compaction"], json!({"type":"summarize"}));
        }
    }
}

#[tokio::test]
async fn compatible_requests_keep_a_catalogue_limit() {
    let body = foreign("chat", json!({"model":"m","messages":[{"role":"user","content":"hi"}]})).await;
    assert_eq!(body["max_tokens"], 64_000);
}

#[tokio::test]
async fn only_the_official_endpoint_requires_a_limit_when_the_payload_default_does_not_match() {
    let cfg = ck_config::Config::parse(
        r#"
requests:
  payload:
    default:
      - models: [{name: compatible-model, protocol: claude, not-exist: [messages]}]
        params: {max_tokens: 4096}
"#,
    )
    .unwrap();
    let upstream = StreamUpstream::start([Reply::sse(SSE)]).await;
    let mut key = credential("claude", "https://api.anthropic.com", "sk-ant-api03-test");
    key.attributes.insert("proxy_url".into(), "http://127.0.0.1:1".into());
    let mut official = Fixture::with(key, &upstream.url(), MODEL);
    official.exchange.cfg = cfg.clone();
    let error = attempt(&official, TRANSLATED[0])
        .await
        .unwrap()
        .err()
        .expect("missing limit");
    assert_eq!(error.status, 400);
    assert_eq!(error.body, "max_tokens is required");
    let mut compatible = Fixture::new(&upstream, MODEL);
    compatible.exchange.cfg = cfg;
    attempt(&compatible, TRANSLATED[0])
        .await
        .unwrap()
        .unwrap()
        .producer
        .await
        .unwrap()
        .unwrap();
    assert_eq!(upstream.requests(), 1);
    assert!(sent(&upstream).0.get("max_tokens").is_none());
}
