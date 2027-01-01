//! The bytes of an API-key request: header order, casing and values, the wire order on
//! Anthropic's origin, and the body. The OAuth path's are pinned by
//! `pipeline_reproduces_go_upstream_captures`.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BODY: &str = r#"{"model":"claude-opus-5-5","system":"You are a coding agent.","temperature":0.5,"top_p":0.9,"stream":false,"prompt_cache_options":{"mode":"auto"},"tools":[{"name":"read_file","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"Port the cache fixes."}]}"#;

/// Its id and key are this test's own: a session keeps the date of its first request.
fn api_key_credential(extra: &[(&str, &str)]) -> Credential {
    let mut credential = crate::credentials::from_document(
        Path::new("/fake"),
        Path::new("/fake/claude-wire.json"),
        serde_json::json!({"type": "claude"}).as_object().unwrap().clone(),
    )
    .unwrap()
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
    let req = client_request(BODY.into());

    let credential = api_key_credential(&[]);
    let mut ctx = req.ctx(&executor, &credential, &cfg);
    ctx.today = "2026-10-02".into();
    let prepared = ctx
        .prepare_messages(&req.input(), &req.body, &req.body, false)
        .await
        .unwrap();
    let shown = format!("{:?}\n{:?}\n{}", prepared.headers, prepared.order, prepared.body);
    assert_eq!(masked(&shown), FIRST_PARTY);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let base = format!("http://{address}");
    let upstream = tokio::spawn(one_request(listener));
    let credential = api_key_credential(&[("base_url", &base), ("cloak_mode", "always")]);
    let mut ctx = req.ctx(&executor, &credential, &cfg);
    ctx.today = "2026-10-02".into();
    let mut prepared = ctx
        .prepare_messages(&req.input(), &req.body, &req.body, false)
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

#[test]
fn reminder_uses_credential_then_configured_zone_across_midnight() {
    let _pins = pin_today(None);
    set_clock(Some("2026-10-13T20:00:00Z"));
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let cfg = Config::parse("upstream: {claude: {header-defaults: {timezone: Asia/Tokyo}}}").unwrap();
    let req = client_request(BODY.into());
    let mut credential = api_key_credential(&[]);
    assert_eq!(req.ctx(&executor, &credential, &cfg).today, "2026-10-14");
    let local = clock().unwrap().with_timezone(&chrono::Local).date_naive().to_string();
    assert_eq!(req.ctx(&executor, &credential, &Config::default()).today, local);
    credential.metadata.insert("timezone".into(), "America/New_York".into());
    assert_eq!(req.ctx(&executor, &credential, &cfg).today, "2026-10-13");
    credential.attributes.insert("timezone".into(), "Asia/Shanghai".into());
    assert_eq!(req.ctx(&executor, &credential, &cfg).today, "2026-10-14");
}

#[tokio::test]
async fn private_headers_cannot_set_billing_or_cache_labels() {
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = api_key_credential(&[("cloak_mode", "always")]);
    // Do not pin the wire fixture's session to the current date.
    credential.id = "header-labels.json".into();
    let cfg = Config::parse("").unwrap();
    let mut req = client_request(BODY.into());
    req.headers.insert("x-ck-claude-workload", "test".parse().unwrap());
    let ctx = req.ctx(&executor, &credential, &cfg);
    let prepared = ctx
        .prepare_messages(&req.input(), &req.body, &req.body, false)
        .await
        .unwrap();
    assert!(prepared.body.contains("x-anthropic-billing-header:"));
    assert!(!prepared.body.contains("cc_workload"));
    let fallback = ctx.fallback_billing(
        &req.headers,
        BODY,
        &detect::Detection::default(),
        &session::Continuity::default(),
        None,
    );
    assert!(!fallback.contains("cc_workload"));
    for label in ["compaction", "retry", "helper", "subagent"] {
        req.headers.insert("x-cliproxy-request-type", label.parse().unwrap());
        let telemetry = telemetry::collect(&ctx, &req.input(), &prepared).unwrap();
        assert_eq!(telemetry.request_type, "main");
    }
    req.headers.insert("x-claude-code-agent-id", "agent".parse().unwrap());
    req.headers.insert("x-stainless-retry-count", "1".parse().unwrap());
    let telemetry = telemetry::collect(&ctx, &req.input(), &prepared).unwrap();
    assert_eq!(telemetry.request_type, "retry");
    assert_eq!(telemetry.base_request_type, "subagent");
}

fn confirm_count(req: &mut ClientRequest) {
    req.count = true;
    for (name, value) in [
        ("user-agent", "claude-cli/2.1.280 (external, cli)"),
        ("x-app", "cli"),
        ("anthropic-beta", "claude-code-20250219"),
    ] {
        req.headers.insert(name, value.parse().unwrap());
    }
}

#[tokio::test]
async fn confirmed_count_preserves_client_bytes() {
    let body = r#"{ "model":"claude-opus-5-5", "thinking":{"type":"adaptive"}, "messages":[{"role":"user","content":"x"},{"role":"assistant","content":[{"type":"redacted_thinking","data":"old"},{"type":"text","text":"y"}]},{"role":"user","content":"z"}] }"#;
    let mut req = client_request(body.into());
    confirm_count(&mut req);
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let credential = harness_credential();
    let cfg = Config::parse("").unwrap();
    let ctx = req.ctx(&executor, &credential, &cfg);
    assert!(detect::detect(&req.headers, body, true, &ctx.settings).confirmed);
    let sent = ctx.prepare_count(&req.input(), &req.body, &req.body).await.unwrap();
    assert!(!rawjson::get(&sent.body, "thinking.block_binding").exists());
    assert!(sent.body == body);
}

#[tokio::test]
async fn foreign_search_history_on_generation_and_count() {
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let credential = api_key_credential(&[]);
    let cfg = Config::parse("").unwrap();
    let cases = [
        ("", "", ""),
        ("", r#","citations":[]"#, r#","citations":[]"#),
        (r#"{"type":"web_search_result","encrypted_content":""}"#, "", ""),
        (r#"{"type":"web_search_result"}"#, "", ""),
        (
            "",
            r#","citations":[{"type":"web_search_result_location","encrypted_index":""}]"#,
            "",
        ),
        ("", r#","citations":[{"type":"web_search_result_location"}]"#, ""),
    ];
    let blocks = |entries: &str, citations: &str| {
        format!(
            r#"[{{"type":"web_search_tool_result","tool_use_id":"srvtoolu_x","content":[{entries}]}},{{"type":"text","text":"answer"{citations}}}]"#
        )
    };
    for (entries, citations, keep) in cases {
        let parts = blocks(entries, citations);
        let body = format!(
            r#"{{"model":"claude-haiku-5-5","max_tokens":64,"prompt_cache_options":{{"mode":"explicit"}},"messages":[{{"role":"user","content":"search"}},{{"role":"assistant","content":{parts}}},{{"role":"user","content":"next"}}]}}"#
        );
        let mut req = client_request(body);
        let mut ctx = req.ctx(&executor, &credential, &cfg);
        ctx.contract = true;
        let sent = ctx
            .prepare_messages(&req.input(), &req.body, &req.body, false)
            .await
            .unwrap();
        req.count = true;
        let count = ctx.prepare_count(&req.input(), &req.body, &req.body).await.unwrap();
        confirm_count(&mut req);
        ctx.contract = false;
        let confirmed = ctx.prepare_count(&req.input(), &req.body, &req.body).await.unwrap();
        for (path, prepared) in [("generation", sent), ("count", count), ("confirmed count", confirmed)] {
            assert_eq!(
                rawjson::get(&prepared.body, "messages.1.content").json(),
                blocks("", keep),
                "{path}: {parts}"
            );
        }
    }
}

#[test]
fn foreign_search_keeps_opaque_references_and_stable_history_bytes() {
    let clean = r#"{ "messages": [
        {"role":"user","content":[{"type":"text","text":"hi","citations":[{"type":"web_search_result_location"}]}]},
        {"role":"assistant","content":[
            {"type":"web_search_tool_result","content":[{"encrypted_content":"a\u002fb", "title":"x"}]},
            {"type":"web_search_tool_result","content":{"type":"web_search_tool_result_error"}},
            {"type":"text","text":"a\nb", "citations":[{"type":"char_location"}, {"type":"web_search_result_location","encrypted_index":" x "}],"cache_control":{"type":"ephemeral"}}
        ]}
    ] }"#;
    let body = clean.to_owned();
    let ptr = body.as_ptr();
    let sent = body::sanitize_search_history(body);
    assert_eq!(sent.as_ptr(), ptr);
    assert_eq!(sent, clean);

    let mixed = clean
        .replace(r#""title":"x"}"#, r#""title":"x"},{},{"encrypted_content":""}"#)
        .replace(
            r#"{"type":"char_location"}"#,
            r#"{"type":"web_search_result_location"},{"type":"char_location"}"#,
        );
    assert_eq!(body::sanitize_search_history(mixed.clone()), clean);
    let next = |s: &str| s.replace("\n    ] }", ",\n    {\"role\":\"user\",\"content\":\"next\"}] }");
    assert_eq!(body::sanitize_search_history(next(&mixed)), next(clean));
}
