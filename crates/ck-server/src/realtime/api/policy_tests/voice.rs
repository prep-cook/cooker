//! Direct Realtime selection and wire traffic with both providers available.

use super::*;
use axum::http::{HeaderMap, Uri};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use std::path::Path;

const VOICE: &str = "model=grok-voice-latest";
const CREATE: &str = r#"{"type":"response.create"}"#;
const EVENTS: &[&str] = &[
    r#"{"type":"session.created","session":{"model":"grok-voice-3.0"}}"#,
    r#"{"type":"conversation.created","conversation":{"id":"c"}}"#,
    r#"{"type":"ping","event_id":"p","timestamp":123456}"#,
    r#"{"type":"session.updated"}"#,
    r#"{"type":"conversation.item.added"}"#,
    r#"{"type":"response.created","response":{"id":"r"}}"#,
    r#"{"type":"response.output_item.added"}"#,
    r#"{"type":"response.content_part.added"}"#,
    r#"{"type":"response.output_audio.delta","response_id":"r","audio_duration_ms":20,"delta":"AQID"}"#,
    r#"{"type":"response.output_audio_transcript.delta","delta":"hello"}"#,
    r#"{"type":"response.output_audio_transcript.done","transcript":"hello"}"#,
    r#"{"type":"response.function_call_arguments.done","arguments":"{}"}"#,
    r#"{"type":"response.output_item.done"}"#,
    r#"{"type":"response.done","response":{"id":"r","status":"completed","usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}},"usage":{"output_audio_seconds":2.54,"billable_audio_seconds":1}}"#,
];

struct Fixture {
    rt: Arc<Runtime>,
    proxy: String,
    dials: mpsc::UnboundedReceiver<(Uri, HeaderMap)>,
}

async fn fixture(config: &str, accounts: &[Value]) -> Fixture {
    let (sent, dials) = mpsc::unbounded_channel();
    let app = axum::Router::new().fallback(get(
        move |uri: Uri, headers: HeaderMap, ws: WebSocketUpgrade| async move {
            sent.send((uri.clone(), headers)).unwrap();
            for code in [401, 403, 429] {
                if uri.query() == Some(&format!("model=grok-voice-{code}")) {
                    return (StatusCode::from_u16(code).unwrap(), "private refusal").into_response();
                }
            }
            ws.protocols(["realtime"]).on_upgrade(move |mut socket| async move {
                while let Some(Ok(Message::Text(text))) = socket.recv().await {
                    if text.as_str() == CREATE {
                        for &event in EVENTS {
                            socket.send(Message::Text(event.into())).await.unwrap();
                        }
                    } else {
                        socket.send(Message::Text(text)).await.unwrap();
                    }
                }
            })
        },
    ));
    let (executor, codex) = upstream_fixture(app).await;
    let base = format!("{}/v1", executor.live_endpoints().api_base);
    let cfg = Config::parse(&config.replace("$base", &base)).unwrap();
    let mut credentials = ck_provider::credentials::from_config(&cfg);
    credentials.push(codex);
    for (index, account) in accounts.iter().enumerate() {
        let mut meta = account.as_object().unwrap().clone();
        meta.insert("type".into(), "xai".into());
        meta.insert("base_url".into(), base.clone().into());
        meta.insert("proxy_url".into(), "direct".into());
        let root = Path::new("/fake");
        let path = root.join(format!("voice-{index}.json"));
        credentials.push(
            ck_provider::credentials::from_document(root, &path, meta)
                .unwrap()
                .unwrap(),
        );
    }
    let rt = realtime_test_runtime(cfg, credentials, executor).await;
    let proxy = serve(crate::observability::api::router(&rt, crate::router(rt.clone()))).await;
    Fixture { rt, proxy, dials }
}

impl Fixture {
    fn available(&self) -> bool {
        let routing = self.rt.routing_snapshot();
        let key = routing.view.key(b"held").unwrap();
        routing
            .credentials
            .iter()
            .any(|c| c.provider == "xai" && super::super::can_select_live(&self.rt, &routing, c, key))
    }

    fn check_voice(&mut self, model: &str, token: &str) {
        let (uri, headers) = self.dials.try_recv().unwrap();
        assert_eq!(uri.to_string(), format!("/v1/realtime?model={model}"));
        assert_eq!(headers["authorization"], format!("Bearer {token}"));
        assert_eq!(headers["user-agent"], "cooker");
        for name in [
            "chatgpt-account-id",
            "originator",
            "openai-beta",
            "session-id",
            "sec-websocket-protocol",
        ] {
            assert!(!headers.contains_key(name), "{name}");
        }
    }
}

async fn text(socket: &mut wreq::ws::WebSocket) -> String {
    let message = tokio::time::timeout(Duration::from_secs(5), next_data(socket))
        .await
        .unwrap();
    let WireMessage::Text(text) = message else {
        panic!("expected a text frame")
    };
    text.to_string()
}

/// A browser closes a socket whose answer selects none of the subprotocols it offered.
#[tokio::test]
async fn voice_answers_the_realtime_subprotocol_only() {
    let mut f = fixture("access: {api-keys: [held]}", &[json!({"access_token":"signed-in"})]).await;
    for (offer, forwarded) in [
        ("realtime, openai-insecure-api-key.held", Some("realtime")),
        ("openai-insecure-api-key.held", None),
    ] {
        let response = wreq::Client::new()
            .websocket(format!("{}/v1/realtime?{VOICE}", f.proxy.replacen("http", "ws", 1)))
            .header("authorization", "Bearer held")
            .header("sec-websocket-protocol", offer)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 101);
        let answered = response.headers().get("sec-websocket-protocol");
        assert_eq!(answered.map(|v| v.to_str().unwrap()), forwarded);
        let (_, headers) = f.dials.try_recv().unwrap();
        let sent = headers.get("sec-websocket-protocol");
        assert_eq!(sent.map(|v| v.to_str().unwrap()), forwarded);
    }
}

#[tokio::test]
async fn voice_events_and_zero_usage_on_a_token_limit() {
    let config = "access: {api-keys: [{key: held, limit: {tokens: 1, reset: never}}]}";
    let mut f = fixture(config, &[json!({"access_token":"signed-in"})]).await;
    f.rt.usage_queue().configure(
        true,
        &Config::parse("observability: {usage: {usage-statistics-enabled: true}}").unwrap(),
    );
    assert!(f.available());
    let mut socket = connect_as(&f.proxy, VOICE, "held", Some("local")).await.unwrap();
    f.check_voice("grok-voice-latest", "signed-in");
    let manual: Value = serde_json::from_str(&text(&mut socket).await).unwrap();
    assert_eq!(
        manual["session"]["audio"]["input"]["turn_detection"]["create_response"],
        false
    );
    let update = r#"{"type":"session.update","session":{"type":"realtime","voice":"eve","tools":[{"type":"function","name":"test","parameters":{"type":"object"}}]}}"#;
    socket.send(WireMessage::text(update)).await.unwrap();
    assert_eq!(text(&mut socket).await, update);
    socket.send(WireMessage::text(CREATE)).await.unwrap();
    for event in EVENTS {
        assert_eq!(text(&mut socket).await, *event);
    }
    socket.send(WireMessage::Close(None)).await.unwrap();
    until(|| f.rt.control.request_ids().live() == 0).await;
    f.rt.begin_shutdown();
    f.rt.tasks.wait().await;
    assert_eq!(f.rt.control.quota().standing("key-1").unwrap().used, 0);
    let rows = f.rt.usage_queue().pop_oldest(10);
    // The queue writes one session row followed by one row per completed response.
    assert_eq!(rows.len(), 2);
    let session: Value = serde_json::from_slice(&rows[0]).unwrap();
    assert!(session["usage_scope"].is_null());
    let usage: Value = serde_json::from_slice(&rows[1]).unwrap();
    assert_eq!(usage["usage_scope"], "response:r");
    assert_eq!(usage["tokens"]["total_tokens"], 0);
    assert_eq!(usage["provider"], "xai");
}

#[tokio::test]
async fn voice_api_key_uses_its_prefix_and_upstream_price() {
    let config = "access: {api-keys: [{key: held, models: ['team/grok-voice-*'], limit: {usd: 1, reset: never}}]}
api-keys:
  xai:
    - name: native
      prefix: team
      base-url: $base
      keys: [{api-key: native-token}]
model-prices: [{match: grok-voice-latest, input: 0, output: 1}]";
    let mut f = fixture(config, &[]).await;
    assert!(f.available());
    let mut socket = connect(&f.proxy, "model=team/Grok-Voice-Latest").await.unwrap();
    f.check_voice("Grok-Voice-Latest", "native-token");
    assert!(text(&mut socket).await.contains("session.update"));
    socket.send(WireMessage::text(CREATE)).await.unwrap();
    for event in EVENTS {
        assert_eq!(text(&mut socket).await, *event);
    }
    let (status, body) = connect(&f.proxy, "model=team/grok-voice-other").await.err().unwrap();
    assert_eq!(status, 403);
    assert!(body.contains(crate::observability::model_prices::NO_PRICE));
    assert!(f.dials.is_empty());
}

const KEYED: &str = "access: {api-keys: [held]}";

#[tokio::test]
async fn voice_never_falls_back_to_codex() {
    for (config, accounts, status) in [
        (KEYED, vec![], 503),
        (
            KEYED,
            vec![json!({"access_token":"off","excluded_models":["GROK-voice*"]})],
            503,
        ),
        (
            "access: {api-keys: [{key: held, models: [gpt-realtime]}]}",
            vec![json!({"access_token":"a"})],
            403,
        ),
        (
            "access: {api-keys: [{key: held, limit: {usd: 1, reset: never}}]}",
            vec![json!({"access_token":"a"})],
            403,
        ),
        (
            "access: {api-keys: [held]}\napi-keys: {xai: [{name: other, base-url: 'https://other.invalid/v1', keys: [{api-key: other}]}]}",
            vec![],
            503,
        ),
    ] {
        let f = fixture(config, &accounts).await;
        assert!(!f.available());
        let (got, body) = connect(&f.proxy, VOICE).await.err().unwrap();
        assert_eq!(got, status, "{body}");
        assert!(f.dials.is_empty());
    }
}

#[tokio::test]
async fn voice_secret_stays_local_and_calls_are_refused() {
    let mut f = fixture(KEYED, &[json!({"access_token":"a"})]).await;
    for path in ["/v1/live", "/v1/realtime/calls", "/v1/realtime?model=grok-voice-latest"] {
        let model = if path.contains('?') {
            "gpt-realtime"
        } else {
            "grok-voice-3.0"
        };
        let (status, body) = posted(&f.proxy, path, &offer(model)).await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("Grok voice"));
    }
    let session = r#"{"session":{"model":"grok-voice-latest","instructions":"speak slowly"}}"#;
    let (status, body) = posted(&f.proxy, "/v1/realtime/client_secrets", session).await;
    assert_eq!(status, 200);
    let secret: Value = serde_json::from_str(&body).unwrap();
    let key = secret["value"].as_str().unwrap();
    let mismatch = connect_as(&f.proxy, "model=gpt-realtime", key, None)
        .await
        .err()
        .unwrap();
    assert_eq!(mismatch.0, 403);
    assert!(f.dials.is_empty());
    let mut socket = connect_as(&f.proxy, VOICE, key, None).await.unwrap();
    f.check_voice("grok-voice-latest", "a");
    let update: Value = serde_json::from_str(&text(&mut socket).await).unwrap();
    assert_eq!(update["session"]["instructions"], "speak slowly");
}

#[tokio::test]
async fn voice_affinity_and_codex_share_the_socket_limit() {
    let config = format!(
        "{KEYED}\nrouting: {{session-affinity: true, strategy: round-robin}}\nrealtime: {{max-sockets-per-key: 3}}"
    );
    let mut f = fixture(&config, &[json!({"access_token":"a"}), json!({"access_token":"b"})]).await;
    let _one = connect_as(&f.proxy, VOICE, "held", Some("sticky")).await.unwrap();
    let _two = connect_as(&f.proxy, VOICE, "held", Some("sticky")).await.unwrap();
    let first = f.dials.try_recv().unwrap().1;
    let second = f.dials.try_recv().unwrap().1;
    assert!(matches!(
        first["authorization"].to_str().unwrap(),
        "Bearer a" | "Bearer b"
    ));
    assert_eq!(first["authorization"], second["authorization"]);
    let _other = connect(&f.proxy, "model=gpt-realtime").await.unwrap();
    let (uri, headers) = f.dials.try_recv().unwrap();
    assert_eq!(uri.query(), Some("model=gpt-realtime"));
    assert_eq!(headers["authorization"], "Bearer test-token");
    assert_eq!(connect(&f.proxy, VOICE).await.err().unwrap().0, 429);
    assert!(f.dials.is_empty());
}

#[tokio::test]
async fn voice_refusals_name_grok() {
    let mut f = fixture(KEYED, &[json!({"access_token":"a"})]).await;
    for status in [401, 403, 429] {
        let model = format!("grok-voice-{status}");
        let (got, body) = connect(&f.proxy, &format!("model={model}")).await.err().unwrap();
        assert_eq!(got, status);
        assert!(body.contains("Grok") && !body.contains("Codex") && !body.contains("private refusal"));
        f.check_voice(&model, "a");
    }
}

#[tokio::test]
async fn voice_honors_forced_account_prefixes_and_exclusions() {
    let config = format!("{KEYED}\nrouting: {{force-model-prefix: true}}");
    let account = json!({"access_token":"a","prefix":"team","excluded_models":["grok-voice-latest"]});
    let mut f = fixture(&config, &[account]).await;
    for name in ["grok-voice-3.0", "other/grok-voice-3.0", "team/Grok-Voice-Latest"] {
        let (status, _) = connect(&f.proxy, &format!("model={name}")).await.err().unwrap();
        assert_eq!(status, 503, "{name}");
    }
    assert!(f.dials.is_empty());
    assert!(f.available());
    let _socket = connect(&f.proxy, "model=team/grok-voice-3.0").await.unwrap();
    f.check_voice("grok-voice-3.0", "a");
}
