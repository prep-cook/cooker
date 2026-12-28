//! Realtime admission, settlement, and non-retained metadata through a local upstream.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::routing::get;
use ck_config::Config;
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;
use ck_provider::credential::Credential;
use wreq::ws::message::Message as WireMessage;

use crate::Runtime;
use crate::realtime::fixture::{realtime_test_runtime, test_runtime_in};
use crate::testing::Counts;

pub(super) async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(key: Option<&str>) -> Config {
    Config::parse(&key.map_or_else(String::new, |key| {
        format!("access: {{api-keys: [{{key: {key}, limit: {{tokens: 100, reset: never}}}}]}}\n")
    }))
    .unwrap()
}

pub(super) async fn socket(proxy: &str, key: &str) -> wreq::ws::WebSocketResponse {
    wreq::Client::new()
        .websocket(format!(
            "ws{}/v1/realtime?model=gpt-realtime",
            proxy.trim_start_matches("http")
        ))
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
}

pub(super) async fn next_data(socket: &mut wreq::ws::WebSocket) -> WireMessage {
    loop {
        let message = socket.recv().await.unwrap().unwrap();
        if !matches!(message, WireMessage::Ping(_) | WireMessage::Pong(_)) {
            return message;
        }
    }
}

pub(super) async fn runtime(upstream: axum::Router) -> (Arc<Runtime>, String) {
    let (executor, credential) = upstream_fixture(upstream).await;
    let rt = realtime_test_runtime(config(Some("original-key")), vec![credential], executor).await;
    let proxy = serve(crate::router(rt.clone())).await;
    (rt, proxy)
}

pub(super) async fn upstream_fixture(upstream: axum::Router) -> (CodexExecutor, Credential) {
    let up = serve(upstream).await;
    let executor = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()))
        .with_live_endpoints(format!("{up}/calls"), up);
    let meta = serde_json::json!({"type": "codex", "access_token": "test-token", "proxy_url": "direct"});
    let credential = ck_provider::credentials::from_document(
        std::path::Path::new("/fake"),
        std::path::Path::new("/fake/codex.json"),
        meta.as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap();
    (executor, credential)
}

#[tokio::test]
async fn realtime_control_grant_rotation_and_in_flight_usage() {
    const AUDIO: &str = r#"{"type":"input_audio_buffer.append","audio":"AQID"}"#;
    const REPEATED_USAGE: &str = r#"{"type":"response.done","response":{"id":"resp_once","status":"completed","usage":{"total_tokens":15,"input_tokens":10,"output_tokens":5}}}"#;
    const TRANSCRIPTION: &str = r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"item_1","content_index":0,"usage":{"type":"tokens","input_tokens":4,"output_tokens":2}}"#;
    let upstream = axum::Router::new().fallback(get(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(move |mut socket| async move {
            manual_turns(&mut socket).await;
            assert!(matches!(socket.recv().await, Some(Ok(Message::Text(text))) if text.as_str() == AUDIO));
            for event in [REPEATED_USAGE, REPEATED_USAGE, TRANSCRIPTION] {
                socket.send(Message::Text(event.into())).await.unwrap();
            }
            assert!(matches!(socket.recv().await, Some(Ok(Message::Close(_)))));
        })
    }));
    let (rt, proxy) = runtime(upstream).await;
    let issued = wreq::Client::new()
        .post(format!("{proxy}/v1/realtime/client_secrets"))
        .bearer_auth("original-key")
        .body(r#"{"session":{"type":"realtime","model":"gpt-realtime"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(issued.status().as_u16(), 200);
    let issued: serde_json::Value = issued.json().await.unwrap();
    let grant = issued["value"].as_str().unwrap();
    let response = socket(&proxy, grant).await;
    assert_eq!(response.status().as_u16(), 101);
    assert!(!response.headers().contains_key("x-ck-stream-id"));
    let mut established = response.into_websocket().await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        established.send(WireMessage::text(AUDIO)).await.unwrap();
        for event in [REPEATED_USAGE, REPEATED_USAGE, TRANSCRIPTION] {
            let incoming = next_data(&mut established).await;
            assert!(matches!(incoming, WireMessage::Text(text) if text.as_str() == event));
        }
        assert!(rt.streams().used_frames() > 0);
        assert_eq!(
            rt.control.quota().standing(RECORD).unwrap().used,
            21,
            "charged while open"
        );

        let mut rotated = config(Some("rotated-key"));
        rotated.auth_dir = rt.config().auth_dir.clone();
        assert!(rt.publish_config(rotated));
        assert_eq!(socket(&proxy, grant).await.status().as_u16(), 401);
        assert_eq!(close_code(&mut established).await, 1008);
        while rt.streams().used_frames() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // One settlement for the response and one for the transcription; the end charges neither again.
    assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, 21);
    assert_eq!(rt.control.quota().revisions().live, 2);
    let mut removed = config(None);
    removed.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(removed));
    assert_eq!(socket(&proxy, grant).await.status().as_u16(), 401);
}

async fn close_code(socket: &mut wreq::ws::WebSocket) -> u16 {
    let message = tokio::time::timeout(Duration::from_secs(10), next_data(socket))
        .await
        .expect("the session ends");
    match message {
        WireMessage::Close(Some(close)) => u16::from(close.code),
        other => panic!("{other:?}"),
    }
}

async fn manual_turns(socket: &mut axum::extract::ws::WebSocket) {
    let Some(Ok(Message::Text(update))) = socket.recv().await else {
        panic!("no session update")
    };
    let event: serde_json::Value = serde_json::from_str(update.as_str()).unwrap();
    assert_eq!(
        event["session"]["audio"]["input"]["turn_detection"]["create_response"],
        false
    );
}

/// Answers each `response.create` with a response of 60 tokens, and any other client message with
/// `ANSWER`; counts the first kind.
fn sixty_tokens_each(asked: Arc<std::sync::atomic::AtomicUsize>) -> axum::Router {
    axum::Router::new().fallback(get(move |ws: WebSocketUpgrade| async move {
        ws.on_upgrade(move |mut socket| async move {
            while let Some(Ok(message)) = socket.recv().await {
                let Message::Text(text) = message else { continue };
                if text.contains("session.update") { continue; }
                let answer = if text.as_str() == CREATE {
                    let n = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    format!(r#"{{"type":"response.done","response":{{"id":"resp_{n}","status":"completed","usage":{{"total_tokens":60}}}}}}"#)
                } else {
                    ANSWER.to_owned()
                };
                if socket.send(Message::Text(answer.into())).await.is_err() {
                    return;
                }
            }
        })
    }))
}

const CREATE: &str = r#"{"type":"response.create"}"#;
const ANSWER: &str = r#"{"type":"input_audio_buffer.cleared"}"#;

async fn answered(socket: &mut wreq::ws::WebSocket, message: &str) -> serde_json::Value {
    socket.send(WireMessage::text(message)).await.unwrap();
    match tokio::time::timeout(Duration::from_secs(5), next_data(socket))
        .await
        .unwrap()
    {
        WireMessage::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_open_realtime_session_ends_with_its_client_key() {
    let soon = (chrono::Utc::now() + chrono::TimeDelta::seconds(5)).to_rfc3339();
    let expiring = format!("access: {{api-keys: [{{key: original-key, expires-at: '{soon}'}}]}}\n");
    let keyed = "access: {api-keys: [original-key]}\n";
    // (the case, the access the session opens under, the change that ends it)
    let rows = [
        ("expires by itself", expiring.as_str(), None),
        ("another key takes the id", keyed, Some("access: {api-keys: [other]}\n")),
        (
            "disabled",
            keyed,
            Some("access: {api-keys: [{key: original-key, disabled: true}]}\n"),
        ),
        ("keys after open access", "", Some(keyed)),
    ];
    for (case, access, change) in rows {
        let (executor, credential) = upstream_fixture(sixty_tokens_each(Arc::default())).await;
        let rt = realtime_test_runtime(Config::parse(access).unwrap(), vec![credential], executor).await;
        let proxy = serve(crate::router(rt.clone())).await;
        let publish = |access: &str| {
            let mut config = Config::parse(access).unwrap();
            config.auth_dir = rt.config().auth_dir.clone();
            assert!(rt.publish_config(config));
        };
        let mut client = opened(&proxy).await;
        publish(&format!("debug: true\n{access}"));
        assert_eq!(
            answered(&mut client, AUDIO).await["type"],
            "input_audio_buffer.cleared",
            "{case}: a change that keeps the key keeps the session"
        );
        if let Some(change) = change {
            publish(change);
        }
        assert_eq!(close_code(&mut client).await, 1008, "{case}");
    }
}

#[tokio::test]
async fn realtime_responses_are_charged_as_they_finish_and_refused_at_the_limit() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (rt, proxy) = runtime(sixty_tokens_each(asked.clone())).await;
    let mut client = opened(&proxy).await;
    // The second one starts below the limit of 100 and may pass it.
    for used in [60, 120] {
        assert_eq!(answered(&mut client, CREATE).await["type"], "response.done");
        assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, used);
    }
    let refused = answered(&mut client, CREATE).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["error"]["code"], "insufficient_quota");
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "the refused one never went upstream"
    );
    assert_eq!(
        answered(&mut client, AUDIO).await["type"],
        "input_audio_buffer.cleared",
        "the session stays open"
    );
    assert_eq!(socket(&proxy, KEY).await.status().as_u16(), 429);
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let value: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(value["error"]["code"], "insufficient_quota");
    client.send(WireMessage::Close(None)).await.unwrap();
    rt.begin_shutdown();
    rt.tasks.wait().await;
    assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, 120, "charged once");
}

/// Issues a grant under `issuing`, then uses it once under each later `access` in turn.
async fn grant_statuses(issuing: &str, key: Option<&str>, later: &[&str]) -> Vec<u16> {
    let upstream = axum::Router::new().fallback(get(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut socket| async move { while socket.recv().await.is_some() {} })
    }));
    let (executor, credential) = upstream_fixture(upstream).await;
    let rt = realtime_test_runtime(Config::parse(issuing).unwrap(), vec![credential], executor).await;
    let proxy = serve(crate::router(rt.clone())).await;
    let mut request = wreq::Client::new()
        .post(format!("{proxy}/v1/realtime/client_secrets"))
        .body(r#"{"session":{"type":"realtime","model":"gpt-realtime"}}"#);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let issued = request.send().await.unwrap();
    assert_eq!(issued.status().as_u16(), 200);
    let issued: serde_json::Value = issued.json().await.unwrap();
    let grant = issued["value"].as_str().unwrap();
    let mut statuses = vec![socket(&proxy, grant).await.status().as_u16()];
    for access in later {
        let mut config = Config::parse(access).unwrap();
        config.auth_dir = rt.config().auth_dir.clone();
        assert!(rt.publish_config(config));
        let mut response = socket(&proxy, grant).await;
        let status = response.status().as_u16();
        if status != 101 {
            let refusal = std::mem::replace(
                &mut *response,
                wreq::Response::from(axum::http::Response::new(Vec::<u8>::new())),
            );
            assert!(refusal.text().await.unwrap().contains("invalid_realtime_client_secret"));
        }
        statuses.push(status);
    }
    statuses
}

#[tokio::test]
async fn realtime_grant_ends_with_its_issuing_key() {
    let later = ["access: {api-keys: [issuer, third]}\n", "access: {api-keys: [other]}\n"];
    let statuses = grant_statuses("access: {api-keys: [issuer, other]}\n", Some("issuer"), &later).await;
    assert_eq!(statuses, [101, 101, 401]);
}

#[tokio::test]
async fn realtime_grant_pauses_while_its_issuing_key_is_off_or_expired() {
    let on = "access: {api-keys: [issuer]}\n";
    let later = [
        "access: {api-keys: [{key: issuer, disabled: true}]}\n",
        "access: {api-keys: [{key: issuer, expires-at: '2020-01-01T00:00:00Z'}]}\n",
        on,
    ];
    assert_eq!(grant_statuses(on, Some("issuer"), &later).await, [101, 401, 401, 101]);
}

#[tokio::test]
async fn realtime_open_grant_ends_when_access_is_keyed() {
    let later = ["debug: true\n", "access: {api-keys: [other]}\n"];
    assert_eq!(grant_statuses("", None, &later).await, [101, 101, 401]);
}

#[tokio::test]
async fn realtime_close_releases_selection_probe_and_records_cancellation() {
    use ck_quota::upstream::{Action, CoolingRules, Failed, Observed};

    let upstream = axum::Router::new().fallback(get(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(move |mut socket| async move {
            manual_turns(&mut socket).await;
            assert!(matches!(socket.recv().await, Some(Ok(Message::Close(_)))));
        })
    }));
    let (rt, proxy) = runtime(upstream).await;
    let id = rt.store.snapshot()[0].id.clone();
    let cooldowns = rt.control.selector().upstream();
    let rules = CoolingRules::default();
    let now = std::time::Instant::now();
    let cooled_at = now - rules.max_trusted_cooldown - Duration::from_secs(1);
    cooldowns.apply(
        &id,
        "",
        &Observed::Failure(Failed {
            status: 429,
            go_status: 429,
            retry_after: Some(Duration::from_secs(24 * 3600)),
            text: "usage_limit_reached".into(),
            action: Action {
                cooldown: true,
                ..Action::default()
            },
            ..Failed::default()
        }),
        &rules,
        cooldowns.outside_selection_generation(),
        cooldowns.dispatch(),
        cooled_at,
    );
    assert!(cooldowns.wait(&id, "", now).is_none());

    let mut client = opened(&proxy).await;
    assert!(
        cooldowns.wait(&id, "", std::time::Instant::now()).is_some(),
        "the live session did not hold its selection probe"
    );
    assert_eq!(rt.store.stats().cancelled, 0);
    client.send(WireMessage::Close(None)).await.unwrap();
    until(|| rt.store.stats().cancelled == 1 && cooldowns.wait(&id, "", std::time::Instant::now()).is_none()).await;
    rt.begin_shutdown();
    rt.tasks.wait().await;
}

#[tokio::test]
async fn runtime_shutdown_ends_realtime_and_releases_metadata() {
    let upstream = axum::Router::new().fallback(get(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(move |mut socket| async move {
            manual_turns(&mut socket).await;
            let start = r#"{"type":"session.created","session":{"id":"upstream-session"}}"#;
            socket.send(Message::Text(start.into())).await.unwrap();
            assert!(matches!(socket.recv().await, Some(Ok(Message::Close(_)))));
        })
    }));
    let (rt, proxy) = runtime(upstream).await;
    let response = socket(&proxy, "original-key").await;
    assert_eq!(response.status().as_u16(), 101);
    let mut client = response.into_websocket().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(matches!(next_data(&mut client).await, WireMessage::Text(_)));
        assert!(rt.streams().used_frames() > 0);
        rt.begin_shutdown();
        assert!(matches!(next_data(&mut client).await, WireMessage::Close(Some(close)) if u16::from(close.code.clone()) == 1001));
        rt.tasks.wait().await;
    }).await.unwrap();
    assert_eq!(rt.streams().used_frames(), 0);
}

const AUDIO: &str = r#"{"type":"input_audio_buffer.append","audio":"AQID"}"#;
const OWNED_USAGE: &str = r#"{"type":"response.done","response":{"status":"completed","usage":{"output_tokens":2}}}"#;
const EARLIER_USAGE: &str = r#"{"type":"response.done","response":{"status":"completed","usage":{"output_tokens":9}}}"#;
const NAMED_USAGE: &str = r#"{"type":"response.done","response":{"id":"resp_named","status":"completed","usage":{"total_tokens":3,"output_tokens":3}}}"#;
const KEY: &str = "original-key";
const RECORD: &str = "key-1";

fn scripted_usage(events: &'static [&'static str], dials: Arc<std::sync::atomic::AtomicUsize>) -> axum::Router {
    use std::sync::atomic::Ordering;
    axum::Router::new().fallback(get(move |ws: WebSocketUpgrade| {
        dials.fetch_add(1, Ordering::Relaxed);
        async move {
            ws.on_upgrade(move |mut upstream| async move {
                manual_turns(&mut upstream).await;
                if matches!(upstream.recv().await, Some(Ok(Message::Text(text))) if text.as_str() == AUDIO) {
                    for event in events {
                        upstream.send(Message::Text((*event).into())).await.unwrap();
                    }
                }
                assert!(matches!(upstream.recv().await, Some(Ok(Message::Close(_)))));
            })
        }
    }))
}

async fn opened(proxy: &str) -> wreq::ws::WebSocket {
    let response = socket(proxy, KEY).await;
    assert_eq!(response.status().as_u16(), 101);
    response.into_websocket().await.unwrap()
}

async fn send_and_end(mut socket: wreq::ws::WebSocket, events: &[&str]) {
    socket.send(WireMessage::text(AUDIO)).await.unwrap();
    for event in events {
        assert!(matches!(next_data(&mut socket).await, WireMessage::Text(text) if text.as_str() == *event));
    }
    socket.send(WireMessage::Close(None)).await.unwrap();
}

pub(super) async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition not met");
}

#[tokio::test]
async fn realtime_last_idless_usage_settles_with_named_scope_once() {
    const EVENTS: &[&str] = &[EARLIER_USAGE, OWNED_USAGE, OWNED_USAGE, NAMED_USAGE];
    let (executor, credential) = upstream_fixture(scripted_usage(EVENTS, Arc::default())).await;
    let rt = realtime_test_runtime(config(Some("original-key")), vec![credential], executor).await;
    // The access log gives the session's request its id.
    let proxy = serve(crate::observability::api::router(&rt, crate::router(rt.clone()))).await;
    rt.usage_queue().configure(
        true,
        &Config::parse("observability: {usage: {usage-statistics-enabled: true}}").unwrap(),
    );
    send_and_end(opened(&proxy).await, EVENTS).await;
    let quota = rt.control.quota();
    until(|| quota.revisions().live == 2).await;
    assert_eq!(
        quota.standing(RECORD).unwrap().used,
        5,
        "last session snapshot (2) and one named snapshot (3)"
    );
    rt.begin_shutdown();
    rt.tasks.wait().await;
    assert_eq!(
        quota.revisions().live,
        2,
        "the named response as it finished, the session's own at the end"
    );
    let mut rows: Vec<_> = rt
        .usage_queue()
        .pop_oldest(10)
        .iter()
        .map(|row| {
            let json: serde_json::Value = serde_json::from_slice(row).unwrap();
            // The session's request id, as its logs name it.
            let id = uuid::Uuid::parse_str(json["request_id"].as_str().unwrap()).unwrap();
            assert_eq!(id.get_version_num(), 7, "{json}");
            (
                json["usage_scope"].as_str().unwrap_or_default().to_owned(),
                json["tokens"]["total_tokens"].as_u64(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [(String::new(), Some(2)), ("response:resp_named".into(), Some(3))]
    );
}

#[tokio::test]
async fn realtime_quota_save_failure_refuses_new_admissions_until_retry() {
    use std::sync::atomic::Ordering;
    const EVENTS: &[&str] = &[OWNED_USAGE];
    let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (executor, credential) = upstream_fixture(scripted_usage(EVENTS, dials.clone())).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(Counts::default());
    let (rt, writer) = test_runtime_in(config(Some(KEY)), vec![credential], executor, directory, store.clone()).await;
    let proxy = serve(crate::router(rt.clone())).await;
    let first = opened(&proxy).await;
    let already_live = opened(&proxy).await;
    store.failing.store(true, Ordering::Relaxed);
    send_and_end(first, EVENTS).await;
    let quota = rt.control.quota();
    until(|| quota.fault().is_some()).await;
    assert!(quota.fault().unwrap().contains("the store fails"));
    assert_eq!(quota.standing(RECORD).unwrap().used, 2);
    assert_eq!(quota.revisions().saved, 0);
    let mut refused = socket(&proxy, KEY).await;
    assert_eq!(refused.status().as_u16(), 503);
    let refusal = std::mem::replace(
        &mut *refused,
        wreq::Response::from(axum::http::Response::new(Vec::<u8>::new())),
    );
    assert!(refusal.text().await.unwrap().contains("quota_storage_unavailable"));
    assert_eq!(dials.load(Ordering::Relaxed), 2, "refusal before upstream dial");

    // This session sends and receives usage after a save has actually failed.
    send_and_end(already_live, EVENTS).await;
    until(|| quota.revisions().live == 2).await;
    assert_eq!(quota.standing(RECORD).unwrap().used, 4);
    assert!(quota.fault().is_some());
    assert_eq!(store.used(RECORD), 0);

    store.failing.store(false, Ordering::Relaxed);
    until(|| quota.fault().is_none() && quota.revisions().saved == 2).await;
    assert_eq!(quota.standing(RECORD).unwrap().used, 4);
    assert_eq!(quota.revisions().live, 2, "retry only saves; it never charges again");
    let mut admitted = opened(&proxy).await;
    admitted.send(WireMessage::Close(None)).await.unwrap();
    rt.begin_shutdown();
    rt.tasks.wait().await;
    writer.shutdown().await.unwrap();
    assert_eq!(store.used(RECORD), 4);
}

#[tokio::test]
async fn usd_realtime_keeps_the_cost_of_each_finished_response() {
    use crate::observability::usage_costs::Group;
    let config = |rate| {
        Config::parse(&format!("access: {{api-keys: [{{key: {KEY}, limit: {{usd: 0.00018, reset: never}}}}]}}\nmodel-prices: [{{match: '*', input: 0, output: {rate}}}]\n")).unwrap()
    };
    let (executor, credential) = upstream_fixture(sixty_tokens_each(Arc::default())).await;
    let rt = realtime_test_runtime(config(1), vec![credential], executor).await;
    let proxy = serve(crate::router(rt.clone())).await;
    let mut client = opened(&proxy).await;
    let used = || rt.control.quota().standing(RECORD).unwrap().used;
    assert_eq!(answered(&mut client, CREATE).await["type"], "response.done");
    assert_eq!(used(), 60_000);
    let mut next = config(2);
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
    assert_eq!(answered(&mut client, CREATE).await["type"], "response.done");
    assert_eq!(used(), 180_000);
    let refused = answered(&mut client, CREATE).await;
    assert_eq!(refused["error"]["code"], "insufficient_quota");
    assert!(refused["error"]["message"].as_str().unwrap().contains("USD"));
    client.send(WireMessage::Close(None)).await.unwrap();
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    until(|| rt.costs.report(days.clone(), Group::ClientKey).contains_key(RECORD)).await;
    assert_eq!(rt.costs.report(days, Group::ClientKey)[RECORD].cost_nano_usd, 180_000);
    assert_eq!(used(), 180_000);
}

mod charges;
