//! Executor preparation of a Claude Code request on an OAuth credential: the bytes given to the
//! executor are kept and only the `cch` signature is written. HTTP ingress and delivery are not
//! covered here.

use ck_provider::credential::Credential;

use super::*;

const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const ACCOUNT: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

/// A fake, local-only OAuth credential. The refusing proxy keeps every request on the host.
fn oauth() -> Credential {
    let metadata = json!({
        "type": "claude", "access_token": "sk-ant-oat01-FAKE-LOCAL-ONLY",
        "refresh_token": "sk-ant-ort01-FAKE-LOCAL-ONLY", "account_uuid": ACCOUNT,
        "claude_device_ids": ["0123456789abcdef".repeat(4)], "expired": "2099-01-01T00:00:00Z",
    });
    Credential {
        id: "claude-oauth-local".into(),
        provider: "claude".into(),
        source: ck_provider::credential::Source::File("claude-oauth-local.json".into()),
        disabled: false,
        label: "local fixture".into(),
        attributes: [("proxy_url".to_string(), "http://127.0.0.1:1".to_string())].into(),
        metadata: metadata.as_object().unwrap().clone(),
        group_prices: None,
        revision: 1,
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<(String, String)>>);

impl CaptureObserver for Recorder {
    fn record(&self, event: CaptureEvent<'_>) {
        if let CaptureEvent::Request(request) = event {
            self.0.lock().unwrap().push((
                request.url.to_owned(),
                String::from_utf8_lossy(request.body).into_owned(),
            ));
        }
    }
}

fn confirmed_headers(fixture: &mut Fixture) {
    for (name, value) in [
        ("user-agent", "claude-cli/2.1.280 (external, cli)"),
        ("x-app", "cli"),
        ("x-stainless-package-version", "0.112.1"),
        ("x-stainless-runtime-version", "v26.3.0"),
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
        ("x-claude-code-session-id", SESSION),
    ] {
        fixture.exchange.headers.append(name, value.parse().unwrap());
    }
}

#[tokio::test]
async fn preparing_an_oauth_claude_code_body_writes_only_the_cch_signature() {
    let user_id = format!(
        r#"{{\"device_id\":\"{}\",\"account_uuid\":\"{ACCOUNT}\",\"session_id\":\"{SESSION}\"}}"#,
        "0123456789abcdef".repeat(4)
    );
    for stream in [true, false] {
        // Unusual member order, spacing, escapes and an unknown member: any re-encoding shows.
        let sent = format!(
            "{{ \"messages\": [ {{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"h\\u00e9 <b>\",\
             \"cache_control\":{{\"type\":\"ephemeral\"}}}}]}} ],\n  \"system\":[{{\"type\":\"text\",\"text\":\
             \"x-anthropic-billing-header: cc_version=2.1.280.b5d; cc_entrypoint=cli; cch=00000;\"}},{{\"type\":\"text\",\"text\":\
             \"You are Claude Code, Anthropic's official CLI for Claude.\",\"cache_control\":{{\"type\":\"ephemeral\"}}}}],\
             \"max_tokens\" :32000, \"model\":\"{SONNET}\",\n\"metadata\":{{\"user_id\":\"{user_id}\"}},\
             \"temperature\":1.0, \"stream\":{stream}, \"x_future_member\": {{\"b\":1,\"a\":2}} }}"
        );
        let mut fixture = Fixture::with(oauth(), "https://api.anthropic.com", SONNET);
        confirmed_headers(&mut fixture);
        let recorder = Arc::new(Recorder::default());
        fixture.exchange.usage = UsageSink::default().with_capture(CaptureSink::new(recorder.clone()));
        let (started, _, _request) = fixture.anthropic(sent.as_bytes(), Operation::Generate).await;
        assert!(started.is_err(), "the proxy refuses every connection");
        let (url, body) = recorder.0.lock().unwrap().pop().expect("an upstream request");
        assert_eq!(url, "https://api.anthropic.com/v1/messages?beta=true");
        let at = sent.find("cch=00000").unwrap() + "cch=".len();
        assert_ne!(&body[at..at + 5], "00000", "stream={stream}: signed");
        let unsigned = format!("{}00000{}", &body[..at], &body[at + 5..]);
        assert_eq!(unsigned, sent, "stream={stream}");
    }
}

/// Shaped sign-in requests check the signature's maker. Unshaped routes keep the client's bytes.
#[tokio::test]
async fn reasoning_claude_native_account_signature_policies() {
    let signatures: Value = serde_json::from_str(include_str!("../fixtures/reasoning-signatures.json")).unwrap();
    let history = json!({"model":SONNET,"max_tokens":1024,"messages":[
        {"role":"user","content":"question"},
        {"role":"assistant","content":[
            {"type":"thinking","thinking":"first thought","signature":signatures["gpt"]},
            {"type":"thinking","thinking":"second thought","signature":signatures["grok"]},
            {"type":"text","text":"answer"}
        ]},
        {"role":"user","content":"next"}
    ]});
    let origin = "https://api.anthropic.com";
    let mut key = credential("claude", origin, "sk-ant-api03-fixture");
    key.attributes.insert("proxy_url".into(), "http://127.0.0.1:1".into());
    for (auth, confirmed, forwarded) in [(key, false, true), (oauth(), false, false), (oauth(), true, false)] {
        let label = auth.id.clone();
        let mut history = history.clone();
        let mut fixture = Fixture::with(auth, origin, SONNET);
        if confirmed {
            confirmed_headers(&mut fixture);
            history["metadata"] = json!({"user_id":json!({"device_id":"0123456789abcdef".repeat(4),
                "account_uuid":ACCOUNT,"session_id":SESSION}).to_string()});
            history["system"] = json!([
                {"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.280.b5d; cc_entrypoint=cli; cch=00000;"},
                {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude.","cache_control":{"type":"ephemeral"}}
            ]);
        }
        let recorder = Arc::new(Recorder::default());
        fixture.exchange.usage = UsageSink::default().with_capture(CaptureSink::new(recorder.clone()));
        let (started, _, _) = fixture
            .anthropic(history.to_string().as_bytes(), Operation::Generate)
            .await;
        assert!(started.is_err(), "the proxy refuses every connection");
        let (url, body) = recorder.0.lock().unwrap().pop().expect("an upstream request");
        assert_eq!(url, "https://api.anthropic.com/v1/messages?beta=true");
        for signature in signatures.as_object().unwrap().values() {
            assert_eq!(
                body.contains(signature.as_str().unwrap()),
                forwarded,
                "{label}: confirmed={confirmed}"
            );
        }
    }
}
