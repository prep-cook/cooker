//! A streamed Codex answer that is rejected after its lifecycle events, before any content.

use std::sync::Arc;

use tokio::io::AsyncWriteExt as _;

use super::chat_rejection::{assert_seven_tokens_are_saved, configured_quota_runtime};
use super::stream_upstream::{Reply, StreamUpstream};
use super::{Runtime, response_text};

const OPENING: &str = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1,\"model\":\"up-model\",\"status\":\"in_progress\",\"output\":[]}}\n\ndata: {\"type\":\"response.metadata\",\"metadata\":{\"note\":\"first\"}}\n\n";
const OVERLOADED: &str = "data: {\"type\":\"error\",\"error\":{\"type\":\"service_unavailable_error\",\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}\n\n";
/// A rejection that reports 7 tokens.
const FAILED: &str = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1,\"model\":\"up-model\",\"status\":\"failed\",\"output\":[],\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"},\"usage\":{\"input_tokens\":3,\"output_tokens\":4,\"total_tokens\":7}}}\n\n";
/// The same tokens on a lifecycle event; `OVERLOADED` itself has none.
const COUNTED: &str = "data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1,\"model\":\"up-model\",\"status\":\"in_progress\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":4,\"total_tokens\":7}}}\n\n";
/// A whole answer without usage.
pub(super) const WHOLE: &str = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_b\",\"object\":\"response\",\"created_at\":1,\"model\":\"up-model\",\"status\":\"in_progress\",\"output\":[]}}\n\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_b\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\ndata: {\"type\":\"response.content_part.added\",\"item_id\":\"msg_b\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}\n\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_b\",\"output_index\":0,\"content_index\":0,\"delta\":\"whole\"}\n\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_b\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"whole\",\"annotations\":[]}]}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_b\",\"object\":\"response\",\"created_at\":1,\"model\":\"up-model\",\"status\":\"completed\",\"output\":[]}}\n\n";

const RESPONSES: (&str, &str) = ("/v1/responses", r#"{"model":"up-model","stream":true,"input":"hi"}"#);
const CHAT: (&str, &str) = (
    "/v1/chat/completions",
    r#"{"model":"up-model","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}]}"#,
);
const MESSAGES: (&str, &str) = (
    "/v1/messages",
    r#"{"model":"up-model","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
);

fn entries(a: &str, b: &str, buffering: bool) -> String {
    let key = |name: &str, url: &str| {
        format!(
            "    - {{name: {name}, base-url: '{url}', keys: [{{api-key: key-{name}}}], models: [{{name: up-model}}]}}\n"
        )
    };
    format!(
        "upstream:\n  codex:\n    stream-bootstrap-buffering: {buffering}\napi-keys:\n  codex:\n{}{}",
        key("up-a", a),
        key("up-b", b)
    )
}

pub(super) async fn ask(rt: &Arc<Runtime>, (path, body): (&str, &str)) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer demo-key\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let response = response_text(&mut client).await;
    server.abort();
    response
}

/// Sends `client` to an account that answers `rejected` and one that answers `WHOLE`, and
/// returns the response and the second account's requests. `charged` expects 7 tokens settled.
async fn through(client: (&str, &str), rejected: String, buffering: bool, charged: bool) -> (String, usize) {
    // The opening events arrive well before the rejection.
    let pause = std::time::Duration::from_millis(100);
    let a = StreamUpstream::start([Reply::sse(rejected).throttle(OPENING.len(), pause)]).await;
    let b = StreamUpstream::start([Reply::sse(WHOLE)]).await;
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) =
        configured_quota_runtime(&dir, &entries(&a.url(), &b.url(), buffering), "up-a, up-b").await;
    let response = ask(&rt, client).await;
    assert_eq!(a.requests(), 1, "{response}");
    if charged {
        assert_seven_tokens_are_saved(&counts, writer).await;
    }
    (response, b.requests())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejection_before_content_reaches_another_account() {
    for client in [RESPONSES, CHAT, MESSAGES] {
        for (rejected, charged) in [
            (format!("{OPENING}{OVERLOADED}"), false),
            (format!("{OPENING}{FAILED}"), true),
            (format!("{OPENING}{COUNTED}{OVERLOADED}"), true),
            (OPENING.to_owned(), false),
        ] {
            let (response, second) = through(client, rejected.clone(), true, charged).await;
            assert!(
                response.starts_with("HTTP/1.1 200 "),
                "{} {rejected}\n{response}",
                client.0
            );
            assert_eq!(second, 1, "{} {rejected}\n{response}", client.0);
            assert!(response.contains("whole"), "{response}");
            assert!(response.contains("x-ck-routed-provider: up-b"), "{response}");
            assert!(response.matches("event: response.created").count() <= 1, "{response}");
        }
    }
}

/// Without buffering the first lifecycle event commits the attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_buffering_a_rejection_ends_the_shown_stream() {
    let a = StreamUpstream::start([
        Reply::sse(format!("{OPENING}{OVERLOADED}")).throttle(OPENING.len(), std::time::Duration::from_millis(300))
    ])
    .await;
    let b = StreamUpstream::start([Reply::sse(WHOLE)]).await;
    let dir = tempfile::tempdir().unwrap();
    let (_counts, _writer, rt) =
        configured_quota_runtime(&dir, &entries(&a.url(), &b.url(), false), "up-a, up-b").await;
    let response = ask(&rt, RESPONSES).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("response.created"), "{response}");
    assert_eq!((a.requests(), b.requests()), (1, 0), "{response}");
}

/// A rejection after content belongs to the client's stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejection_after_content_is_not_replayed() {
    let content = &WHOLE[..WHOLE.find("data: {\"type\":\"response.output_item.done\"").unwrap()];
    let a = StreamUpstream::start([
        Reply::sse(format!("{content}{FAILED}")).throttle(content.len(), std::time::Duration::from_millis(300))
    ])
    .await;
    let b = StreamUpstream::start([Reply::sse(WHOLE)]).await;
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries(&a.url(), &b.url(), true), "up-a, up-b").await;
    let response = ask(&rt, RESPONSES).await;
    let (created, delta) = (response.find("response.created"), response.find("whole"));
    assert!(created.is_some() && created < delta, "{response}");
    assert_eq!((a.requests(), b.requests()), (1, 0), "{response}");
    assert_seven_tokens_are_saved(&counts, writer).await;
}

#[tokio::test]
async fn configured_alias_effort_reaches_codex() {
    use serde_json::{Value, json};

    let cases = [
        ("luna", "gpt-6-luna", "", "minimal", "low"),
        ("gemini-3.5-flash-lite", "gpt-6-luna", "", "minimal", "low"),
        (
            "declared(high)",
            "gpt-6-luna",
            ", thinking: {levels: [minimal]}",
            "minimal",
            "minimal",
        ),
        ("unknown", "unlisted-model", "", "minimal", "minimal"),
    ];
    let upstream = StreamUpstream::start(cases.iter().flat_map(|_| [Reply::sse(WHOLE), Reply::sse(WHOLE)])).await;
    let models: Vec<_> = cases
        .iter()
        .map(|(alias, name, thinking, _, _)| {
            let alias = ck_provider::registry::dynamic::canonical_model(alias);
            format!("{{name: {name}, alias: {alias}{thinking}}}")
        })
        .collect();
    let config = format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  codex:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: key-a}}], models: [{}]}}\n",
        upstream.url(),
        models.join(", "),
    );
    let rt = crate::testing::runtime(&config).await;
    let mut expected = Vec::new();
    for (alias, name, _, effort, snapped) in cases {
        for (path, body) in [
            (
                "/v1/chat/completions",
                json!({"model":alias,"messages":[{"role":"user","content":"hi"}],"reasoning_effort":effort}),
            ),
            (
                "/v1/responses",
                json!({"model":alias,"input":"hi","reasoning":{"effort":effort}}),
            ),
        ] {
            let response = ask(&rt, (path, &body.to_string())).await;
            assert!(response.starts_with("HTTP/1.1 200 "), "{alias} {path}: {response}");
            expected.push((json!(name), json!(snapped)));
        }
    }
    let actual: Vec<_> = upstream
        .captured()
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            (body["model"].clone(), body["reasoning"]["effort"].clone())
        })
        .collect();
    assert_eq!(actual, expected, "Chat then Responses for each configured alias");
}

#[tokio::test]
async fn configured_alias_effort_reaches_responses_compat() {
    use serde_json::{Value, json};

    let reply = || {
        Reply::status(
            400,
            "application/json",
            r#"{"error":{"message":"test refusal","type":"invalid_request_error"}}"#,
        )
    };
    let upstream = StreamUpstream::start([reply(), reply()]).await;
    let config = format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: gpt-6-luna, alias: luna}}, {{name: unlisted-model, alias: unknown}}]}}\n",
        upstream.url(),
    );
    let rt = crate::testing::runtime(&config).await;
    for model in ["luna", "unknown"] {
        let body = json!({"model":model,"input":"hi","stream":true,"reasoning":{"effort":"minimal"}});
        let response = ask(&rt, ("/v1/responses", &body.to_string())).await;
        assert!(response.starts_with("HTTP/1.1 400 "), "{model}: {response}");
    }
    let captured = upstream.captured();
    assert_eq!(captured.len(), 2);
    for (request, (model, effort)) in captured
        .iter()
        .zip([("gpt-6-luna", "low"), ("unlisted-model", "minimal")])
    {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], model);
        assert_eq!(body["reasoning"]["effort"], effort, "{body}");
    }
}
