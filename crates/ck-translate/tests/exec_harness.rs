mod support;
use ck_provider::codec::{Operation, chat::request::ChatCapability, event::Direction};
use ck_stream::Terminal;
use std::time::Duration;
use support::{Streams, fence, identity};

const REQUEST: &[u8] = br#"{"model":"client-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;

#[tokio::test]
async fn fence_refuses_a_truncated_request() {
    let streams = Streams::new();
    let mut writer = streams.request();
    let mut ingress = ck_translate::chat::request::Ingress::new(
        &mut writer,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        1 << 20,
    )
    .unwrap();
    assert!(
        fence(
            &mut ingress,
            &mut writer,
            &REQUEST[..REQUEST.len() - 1],
            7,
            &ChatCapability
        )
        .is_err()
    );
}

#[tokio::test]
async fn streams_read_published_records_under_the_manual_clock() {
    let streams = Streams::new();
    let mut writer = streams.request();
    let start = writer.now();
    streams.advance(Duration::from_millis(250));
    assert_eq!(writer.now() - start, Duration::from_millis(250));

    let mut stalled = streams.reader(writer.id());
    writer.append(b"event: one\n\n").unwrap();
    writer.append(b"event: two\n\n").unwrap();
    let published = streams.published(writer.id());
    assert_eq!(published.records.len(), 2);
    assert_eq!(published.terminal, None);

    let id = writer.id();
    let reading = tokio::spawn(async move {
        let streams = streams;
        let published = streams.read_to_end(id).await;
        (streams, published)
    });
    tokio::task::yield_now().await;
    writer.finish(Terminal::Done);
    let (streams, published) = reading.await.unwrap();
    assert_eq!(published.bytes(), b"event: one\n\nevent: two\n\n");
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert!(
        stalled.try_next().is_ready(),
        "an unread reader still sees every record"
    );
    drop(stalled);
    drop(writer);
    drop(streams);
}

#[tokio::test]
async fn configured_base_urls_send_one_request_to_the_provider_path() {
    use ck_config::Config;
    use ck_provider::{Executors, codec::ClientCapability, credentials::from_config};
    use support::Exchange;
    use support::upstream::{Reply, StreamUpstream};

    const BODY: &[u8] =
        br#"{"model":"client-model","stream":true,"max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#;
    let executors = Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    let streams = Streams::new();
    let cases = [
        ("claude", "/v1/messages/", "/v1/messages?beta=true"),
        ("codex", "/v1/responses", "/v1/responses"),
        ("xai", "/v1/responses", "/v1/responses"),
        ("meta", "/v1/responses", "/v1/responses"),
        ("openai-compatibility", "/v2/chat/completions", "/v2/chat/completions"),
        (
            "gemini",
            "/v1beta/models/fixture-model:streamGenerateContent",
            "/v1beta/models/fixture-model:streamGenerateContent?alt=sse",
        ),
        ("interactions", "/v1beta/interactions", "/v1beta/interactions"),
        (
            "vertex",
            "/v1",
            "/v1/publishers/google/models/fixture-model:streamGenerateContent?alt=sse",
        ),
    ];
    for (family, pasted, expected) in cases {
        let mock = StreamUpstream::start([Reply::status(400, "application/json", "{}")]).await;
        let base = format!("{}/relay{pasted}", mock.url());
        let cfg = Config::parse(&format!(
            "api-keys: {{{family}: [{{base-url: '{base}', keys: [{{api-key: test-key}}]}}]}}"
        ))
        .unwrap();
        let credential = from_config(&cfg).pop().unwrap();
        let mut exchange = Exchange::new(credential, "fixture-model", "/v1/chat/completions");
        exchange.cfg = cfg;
        let attempt = exchange.attempt();
        let mut writer = streams.request();
        let response = streams.response(&writer);
        let readers = streams.readers(response.id());
        let mut ingress = ck_translate::chat::request::Ingress::new(
            &mut writer,
            &streams.store,
            identity(Direction::Request),
            Operation::Generate,
            1 << 20,
        )
        .unwrap();
        let client = fence(&mut ingress, &mut writer, BODY, 7, &ClientCapability).unwrap();
        let validated = executors
            .refence(&attempt, client.view())
            .unwrap_or_else(|error| panic!("{family}: {error:?}"));
        let mut request = exchange.request_with(validated, BODY);
        let result = executors
            .start(&attempt, &mut request, &mut writer, response, readers)
            .await;
        let recorded = mock.captured();
        assert_eq!(recorded.len(), 1, "{family}: {:?}", result.err());
        assert_eq!(recorded[0].path, format!("/relay{expected}"), "{family}");
    }
}
