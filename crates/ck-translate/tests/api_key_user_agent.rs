//! The user agent an API key sends, observed by a loopback upstream.
mod support;

use ck_provider::Executors;
use ck_provider::codec::RequestIngress;
use support::upstream::{Reply, StreamUpstream};
use support::{Exchange, Streams, identity};

const BODY: &[u8] =
    br#"{"model":"test-model","messages":[{"role":"user","content":"hi"}],"max_tokens":16,"stream":true}"#;

/// The user agent of the one request `exchange` sends to an upstream that refuses it.
async fn user_agent(upstream: &StreamUpstream, exchange: &Exchange) -> Option<String> {
    let executors = Executors {
        claude: ck_provider::claude::ClaudeExecutor::new(upstream.url()).unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    let streams = Streams::new();
    let mut writer = streams.request();
    let response = streams.response(&writer);
    let readers = streams.readers(response.id());
    let attempt = exchange.attempt();
    let mut ingress = ck_translate::chat::request::Ingress::new(
        &mut writer,
        &streams.store,
        identity(ck_provider::codec::event::Direction::Request),
        ck_provider::codec::Operation::Generate,
        1 << 20,
    )
    .unwrap();
    ingress.advance(&mut writer, BODY).unwrap();
    let validated = ingress
        .finish(&mut writer, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| executors.refence(&attempt, fenced.view()))
        .unwrap();
    let mut request = exchange.request_with(validated, BODY);
    let error = executors
        .start(&attempt, &mut request, &mut writer, response, readers)
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, 400, "{error:?}");
    let captured = upstream.captured();
    assert_eq!(captured.len(), 1);
    captured[0].header("user-agent").map(str::to_owned)
}

async fn check(provider: &str) {
    for custom in [false, true] {
        let upstream =
            StreamUpstream::start([Reply::status(400, "application/json", r#"{"error":"test rejection"}"#)]).await;
        let credential = support::credential(provider, &upstream.url(), "test-api-key");
        let model = if provider == "codex" {
            "gpt-5.6-luna"
        } else {
            "test-model"
        };
        let mut exchange = Exchange::new(credential, model, "/v1/chat/completions");
        exchange.headers.insert("user-agent", "caller/1".parse().unwrap());
        if custom {
            exchange
                .credential
                .attributes
                .insert("header:User-Agent".into(), "configured/1".into());
        }
        let sent = user_agent(&upstream, &exchange).await;
        assert_eq!(sent.as_deref(), Some("cooker"), "{provider}, custom={custom}");
    }
}

macro_rules! provider_test {
    ($name:ident, $provider:literal) => {
        #[tokio::test]
        async fn $name() {
            check($provider).await;
        }
    };
}

provider_test!(openai_compat, "openai-compatibility");
provider_test!(claude, "claude");
provider_test!(codex, "codex");
provider_test!(gemini, "gemini");
provider_test!(vertex, "vertex");
provider_test!(xai, "xai");
provider_test!(kimi, "kimi");
provider_test!(meta, "meta");
provider_test!(devin, "devin");

#[tokio::test]
async fn xai_identity_uses_auth_kind_not_endpoint_mode() {
    for (kind, using_api, expected) in [("oauth", "true", "configured/1"), ("apikey", "false", "cooker")] {
        let upstream = StreamUpstream::start([Reply::status(400, "application/json", "{}")]).await;
        let mut credential = support::credential("xai", &upstream.url(), "test-key");
        for (key, value) in [
            ("auth_kind", kind),
            ("using_api", using_api),
            ("header:User-Agent", "configured/1"),
        ] {
            credential.attributes.insert(key.into(), value.into());
        }
        let exchange = Exchange::new(credential, "grok-4.3", "/v1/responses");
        assert_eq!(user_agent(&upstream, &exchange).await.as_deref(), Some(expected));
    }
}
