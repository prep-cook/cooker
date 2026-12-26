use crate::*;

const KEY: &str = "sk-ant-api03-FAKE-LOCAL-ONLY";
const MODEL: &str = "claude-sonnet-4-5-20250929";
const SESSION: &str = "11111111-2222-4333-8444-555555555555";

/// The headers of a Claude Code main turn.
const CLAUDE_CODE: &[(&str, &str)] = &[
    ("user-agent", "claude-cli/2.1.280 (external, cli)"),
    ("x-app", "cli"),
    ("content-type", "application/json"),
    ("x-stainless-lang", "js"),
    ("x-stainless-runtime", "node"),
    ("x-stainless-retry-count", "0"),
    ("x-stainless-timeout", "600"),
    ("x-stainless-os", "MacOS"),
    ("x-stainless-arch", "arm64"),
    ("x-stainless-package-version", "0.112.1"),
    ("x-stainless-runtime-version", "v26.3.0"),
    ("anthropic-version", "2023-06-01"),
    ("anthropic-beta", "claude-code-20250219,interleaved-thinking-2025-05-14"),
    ("x-claude-code-session-id", SESSION),
];

fn start_claude(mock: &Mock) -> Service {
    let mut service = Service::configured(
        true,
        &format!(
            "api-keys:\n  claude:\n    - name: mock-claude\n      base-url: {}\n      keys:\n        - api-key: {KEY}\n          models:\n            - name: {MODEL}\n",
            mock.base_url().trim_end_matches("/v1"),
        ),
    );
    service.limit(CLIENT_KEY, 1000);
    service.start();
    service
}

/// The server hands the executor the client's own bytes: a Claude Code request goes upstream as
/// written: member order,
/// whitespace, escapes, cache markers and metadata.
#[test]
fn a_claude_code_request_reaches_the_upstream_byte_for_byte() {
    let user_id = format!(
        r#"{{\"device_id\":\"{}\",\"account_uuid\":\"\",\"session_id\":\"{SESSION}\"}}"#,
        "a".repeat(64)
    );
    let body = |stream: bool| {
        format!(
            "{{ \"messages\": [ {{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"h\\u00e9 <b>\",\
             \"cache_control\":{{\"type\":\"ephemeral\"}}}}]}} ],\n  \"system\":[{{\"type\":\"text\",\"text\":\
             \"You are Claude Code, Anthropic's official CLI for Claude.\",\"cache_control\":{{\"type\":\"ephemeral\"}}}}],\
             \"max_tokens\" :32000, \"model\":\"{MODEL}\",\n\"metadata\":{{\"user_id\":\"{user_id}\"}},\
             \"temperature\":1.0, \"stream\":{stream}, \"x_future_member\": {{\"b\":1,\"a\":2}} }}"
        )
    };
    let events = [
        r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-5-20250929","stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let message = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
    let mock = Mock::start(vec![
        Reply::Sse {
            events: events.iter().map(|data| data.to_string()).collect(),
            hold_before: None,
            truncate: false,
        },
        Reply::Json(200, message.into()),
    ]);
    let service = start_claude(&mock);
    for (n, stream) in [true, false].into_iter().enumerate() {
        let sent = body(stream);
        let reply = http::post_to(service.port, "/v1/messages", Some(CLIENT_KEY), CLAUDE_CODE, &sent);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let seen = mock.seen();
        assert_eq!(seen.len(), n + 1);
        assert_eq!(seen[n].path, "/v1/messages?beta=true");
        assert_eq!(seen[n].auth.as_deref(), Some(format!("Bearer {KEY}").as_str()));
        assert_eq!(seen[n].body, sent, "stream={stream}");
    }
}

/// Messages and its count admit a body above the other routes' 64 MiB. A custom base URL has no
/// token-counting endpoint, so an admitted count is answered with that refusal, not 413.
#[test]
fn a_claude_body_above_64_mib_reaches_the_upstream() {
    const SIZE: usize = 70_000_000;
    let message = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
    let mock = Mock::start(vec![Reply::Json(200, message.into())]);
    let service = start_claude(&mock);
    let start = format!(r#"{{"model":"{MODEL}","messages":[{{"role":"user","content":"hi"}}]"#);
    for (path, end, status, answer) in [
        ("/v1/messages", r#","max_tokens":16}"#, "200", r#""id":"msg_1""#),
        ("/v1/messages/count_tokens", "}", "400", "no token-counting endpoint"),
    ] {
        let body = format!("{start}{}{end}", " ".repeat(SIZE - start.len() - end.len()));
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: Bearer {CLIENT_KEY}\r\nContent-Type: application/json\r\nContent-Length: {SIZE}\r\n\r\n"
        );
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        // A debug build takes well over `WAIT` on a body this large.
        stream.set_read_timeout(Some(WAIT * 8)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        // A refusal may close the connection mid-body; its status is read either way.
        let _ = std::io::Write::write_all(&mut stream, head.as_bytes())
            .and_then(|()| std::io::Write::write_all(&mut stream, body.as_bytes()));
        let (head, reply) = http::read_message(&mut stream).expect("a response");
        assert_eq!(&head[9..12], status, "{path}");
        assert!(String::from_utf8_lossy(&reply).contains(answer), "{path}");
    }
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages?beta=true");
}
