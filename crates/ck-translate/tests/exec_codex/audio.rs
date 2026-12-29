use ck_provider::codec::Operation;
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;
use serde_json::{Value, json};

use crate::codex_socket::{CodexSocket, act, answer, produce, start};
use crate::common::{MODEL, finish, json_body, run_on, sse};
use crate::support::upstream::{Reply, StreamUpstream};
use crate::support::{Exchange, Streams, credential};

const INPUT: &str = r#"{"model":"client-model","input":[{"type":"message","role":"user","content":[{"type":"input_audio","input_audio":{"data":"YWJj","format":"wav"}}]}]}"#;

fn routed(host: &str, local: &str) -> (CodexExecutor, String) {
    let addr: std::net::SocketAddr = local.strip_prefix("http://").unwrap().parse().unwrap();
    let client = wreq::Client::builder()
        .no_proxy()
        .resolve(host.to_ascii_lowercase(), addr)
        .build()
        .unwrap();
    let executor = CodexExecutor::with_client(client, CodexOAuth::new(wreq::Client::new()));
    (executor, format!("http://{host}:{}", addr.port()))
}

fn assert_audio(body: &Value, url: bool) {
    let part = &body["input"][0]["content"][0];
    let expected = if url {
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,YWJj"})
    } else {
        json!({"type":"input_audio","input_audio":{"data":"YWJj","format":"wav"}})
    };
    assert_eq!(*part, expected, "{body}");
}

async fn http(host: &str, operation: Operation, url: bool) {
    let (path, reply) = if operation == Operation::Compact {
        (
            "/responses/compact",
            Reply::json(r#"{"id":"cmp_1","object":"response.compaction","created_at":4,"output":[]}"#),
        )
    } else {
        ("/responses", Reply::sse(sse()))
    };
    let upstream = StreamUpstream::start([reply]).await;
    let (executor, base) = routed(host, &upstream.url());
    let exchange = Exchange::new(credential("codex", &base, "sk-up"), MODEL, "/v1/responses");
    let streams = Streams::new();
    let (started, id, _request) = run_on(
        (&executor, None),
        &streams,
        &exchange,
        "responses",
        operation,
        INPUT.as_bytes(),
        64,
    )
    .await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    let seen = upstream.captured();
    assert_eq!(seen[0].path, path);
    assert_audio(&json_body(&seen[0]), url);
}

#[tokio::test]
async fn audio_refusal_http_matches_only_official_hosts() {
    for (host, url) in [
        ("api.openai.com", true),
        ("US.Api.OpenAI.Com.", true),
        ("us.eu.api.openai.com", false),
        ("api.openai.com.invalid", false),
        ("notapi.openai.com", false),
        ("gateway.invalid", false),
    ] {
        http(host, Operation::Generate, url).await;
    }
}

#[tokio::test]
async fn audio_refusal_compact_uses_audio_url() {
    http("api.openai.com", Operation::Compact, true).await;
}

#[tokio::test]
async fn audio_refusal_socket_uses_audio_url() {
    let upstream = CodexSocket::start([act(answer("resp_1", 3))]).await;
    let mut credential = upstream.api_key();
    let (executor, base) = routed("eu.api.openai.com", &credential.attributes["base_url"]);
    credential.attributes.insert("base_url".into(), base);
    let exchange = Exchange::new(credential, MODEL, "/v1/responses");
    let streams = Streams::new();
    let (turn, response, _request) = start(&streams, &exchange, &executor, INPUT).await;
    let (body, control) = turn.unwrap();
    assert!(control.is_some());
    produce(&streams, body, response).await.0.unwrap();
    assert_audio(&upstream.sent()[0], true);
}
