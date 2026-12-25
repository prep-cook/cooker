//! The bytes of an API-key request: header order, casing and values, the wire order on
//! Anthropic's origin, and the body. The OAuth path's are pinned by
//! `pipeline_reproduces_go_upstream_captures`.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BODY: &str = r#"{"model":"claude-opus-5-5","system":"You are a coding agent.","temperature":0.5,"top_p":0.9,"stream":false,"prompt_cache_options":{"mode":"auto"},"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"Port the cache fixes."}]}"#;

/// Its id and key are this test's own: a session keeps the date of its first request.
fn api_key_credential(extra: &[(&str, &str)]) -> Credential {
    let mut credential = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/claude-wire.json"),
        serde_json::json!({"type": "claude"}).as_object().unwrap().clone(),
    )
    .unwrap();
    for (key, value) in [("api_key", "fake-wire-key")].iter().chain(extra) {
        credential.attributes.insert((*key).into(), (*value).into());
    }
    credential
}

/// Values drawn once per process (session and user ids, and the signature over them).
fn masked(text: &str) -> String {
    let uuid = regex::Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    let hex = regex::Regex::new(r"[0-9a-f]{64}").unwrap();
    let cch = regex::Regex::new(r"cch=[0-9a-f]{5};").unwrap();
    let text = uuid.replace_all(text, "<uuid>");
    let text = hex.replace_all(&text, "<hex>");
    cch.replace_all(&text, "cch=<cch>;").into_owned()
}

/// Answers one request with an empty message and returns its head and body as received.
async fn one_request(listener: tokio::net::TcpListener) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut seen = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0, "the request ended early");
        seen.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&seen);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length: usize = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            if body.len() >= length {
                break;
            }
        }
    }
    let answer =
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    socket.write_all(answer.as_bytes()).await.unwrap();
    String::from_utf8(seen).unwrap()
}

#[tokio::test]
async fn api_key_requests_keep_their_bytes() {
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let cfg = Config::parse("").unwrap();
    let req = client_request(BODY.into(), Default::default());

    let credential = api_key_credential(&[]);
    let mut ctx = Ctx::new(
        &executor,
        &credential,
        (&req.model, None, None),
        &cfg,
        Default::default(),
    );
    ctx.today = "2026-10-02".into();
    let prepared = ctx
        .prepare_messages(&Input::of(&req), &req.body, &req.original_body, false)
        .await
        .unwrap();
    let shown = format!("{:?}\n{:?}\n{}", prepared.headers, prepared.order, prepared.body);
    assert_eq!(masked(&shown), FIRST_PARTY);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let base = format!("http://{address}");
    let upstream = tokio::spawn(one_request(listener));
    let credential = api_key_credential(&[("base_url", &base), ("cloak_mode", "always")]);
    let mut ctx = Ctx::new(
        &executor,
        &credential,
        (&req.model, None, None),
        &cfg,
        Default::default(),
    );
    ctx.today = "2026-10-02".into();
    let mut prepared = ctx
        .prepare_messages(&Input::of(&req), &req.body, &req.original_body, false)
        .await
        .unwrap();
    executor
        .send(&ctx, &mut prepared, "/v1/messages", None, &Default::default(), None)
        .await
        .unwrap();
    let sent = upstream.await.unwrap().replace(&address, "<origin>");
    assert_eq!(masked(&sent).replace("\r\n", "\n"), GATEWAY_CLOAKED);
}

const FIRST_PARTY: &str = r##"[("Accept", "application/json"), ("Content-Type", "application/json"), ("User-Agent", "cooker"), ("anthropic-version", "2023-06-01"), ("Accept-Encoding", "gzip, deflate, br, zstd"), ("X-Api-Key", "fake-wire-key")]
["Accept", "Content-Type", "User-Agent", "anthropic-version", "Host", "Accept-Encoding", "Content-Length", "X-Api-Key"]
{"model":"claude-opus-5-5","system":[{"type":"text","text":"You are a coding agent.","cache_control":{"type":"ephemeral"}}],"stream":false,"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":[{"type":"text","text":"Port the cache fixes.","cache_control":{"type":"ephemeral"}}]}]}"##;

/// The request head (CRLF shown as LF) and body.
const GATEWAY_CLOAKED: &str = r##"POST /v1/messages?beta=true HTTP/1.1
Host: <origin>
User-Agent: claude-cli/2.1.280 (external, cli)
Content-Length: 1144
Accept: application/json
Accept-Encoding: gzip, deflate, br, zstd
Anthropic-Beta: claude-code-20250219,interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05,mid-conversation-system-2026-04-07,per-turn-control-2026-07-01,mid-conversation-tool-changes-2026-07-01,mid-conversation-system-clear-at-2026-08-21,effort-2025-11-24,server-side-fallback-2026-06-01
Anthropic-Dangerous-Direct-Browser-Access: true
Anthropic-Version: 2023-06-01
Authorization: Bearer fake-wire-key
Connection: keep-alive
Content-Type: application/json
X-App: cli
X-Claude-Code-Session-Id: <uuid>
X-Stainless-Arch: arm64
X-Stainless-Lang: js
X-Stainless-Os: MacOS
X-Stainless-Package-Version: 0.112.1
X-Stainless-Retry-Count: 0
X-Stainless-Runtime: node
X-Stainless-Runtime-Version: v26.3.0
X-Stainless-Timeout: 600

{"model":"claude-opus-5-5","system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.280.e52; cc_entrypoint=cli;"},{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude.","cache_control":{"type":"ephemeral"}}],"stream":false,"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":[{"type":"text","text":"<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# currentDate\nToday's date is 2026-10-02.\n\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not respond to this context unless it is highly relevant to your task.\n</system-reminder>\n\n"},{"type":"text","text":"Port the cache fixes.","cache_control":{"type":"ephemeral"}}]},{"role":"system","content":[{"type":"text","text":"You are a coding agent.","cache_control":{"type":"ephemeral"}}]}],"fallbacks":[{"model":"claude-opus-4-8"}],"metadata":{"user_id":"{\"device_id\":\"<hex>\",\"account_uuid\":\"\",\"session_id\":\"<uuid>\"}"}}"##;
