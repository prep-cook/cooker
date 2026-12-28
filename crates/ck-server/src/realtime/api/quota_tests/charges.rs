use super::*;

fn publish(rt: &Runtime, yaml: &str) {
    let mut config = Config::parse(yaml).unwrap();
    config.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(config));
}

async fn configured(yaml: &str, upstream: axum::Router) -> (Arc<Runtime>, String) {
    let (executor, credential) = upstream_fixture(upstream).await;
    let rt = realtime_test_runtime(Config::parse(yaml).unwrap(), vec![credential], executor).await;
    let proxy = serve(crate::router(rt.clone())).await;
    (rt, proxy)
}

const PRICE: &str = "model-prices: [{match: '*', input: 0, output: 1}]";
const USD: &str = "access: {api-keys: [{key: original-key, limit: {usd: 1, reset: never}, requests-per-minute: 2}]}";

fn scripted(replies: &'static [&'static str]) -> axum::Router {
    axum::Router::new().fallback(get(move |ws: WebSocketUpgrade| async move {
        ws.on_upgrade(move |mut socket| async move {
            let mut replies = replies.iter().copied();
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                if !text.contains("session.update") {
                    socket
                        .send(Message::Text(replies.next().unwrap().into()))
                        .await
                        .unwrap();
                }
            }
        })
    }))
}

const DONE: &str = r#"{"type":"response.done","response":{"id":"b","usage":{"total_tokens":3}}}"#;

#[tokio::test]
async fn refused_create_does_not_take_the_next_debit() {
    let upstream = scripted(&[
        r#"{"type":"response.created","response":{"id":"a"}}"#,
        r#"{"type":"error","error":{"code":"conversation_already_has_active_response"}}"#,
        r#"{"type":"response.done","response":{"id":"a"}}"#,
        DONE,
    ]);
    let (rt, proxy) = runtime(upstream).await;
    let mut client = opened(&proxy).await;
    assert_eq!(answered(&mut client, CREATE).await["response"]["id"], "a");
    assert_eq!(answered(&mut client, CREATE).await["type"], "error");
    assert_eq!(answered(&mut client, AUDIO).await["response"]["id"], "a");
    publish(&rt, &format!("{USD}\n{PRICE}"));
    assert_eq!(answered(&mut client, CREATE).await["response"]["id"], "b");
    assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, 3_000);
}

#[tokio::test]
async fn refusal_matches_the_named_create_not_the_latest() {
    let upstream = scripted(&[
        ANSWER,
        r#"{"type":"error","event_id":"server","error":{"event_id":"first","code":"conversation_already_has_active_response"}}"#,
        DONE,
    ]);
    let (rt, proxy) = runtime(upstream).await;
    let mut client = opened(&proxy).await;
    let first = r#"{"type":"response.create","event_id":"first"}"#;
    assert_eq!(answered(&mut client, first).await["type"], "input_audio_buffer.cleared");
    publish(&rt, &format!("{USD}\n{PRICE}"));
    assert_eq!(answered(&mut client, CREATE).await["type"], "error");
    assert_eq!(answered(&mut client, AUDIO).await["response"]["id"], "b");
    assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, 3_000);
}

#[tokio::test]
async fn overlapping_turns_keep_their_admissions() {
    let upstream = scripted(&[
        r#"{"type":"response.created","response":{"id":"a"}}"#,
        r#"{"type":"response.created","response":{"id":"b"}}"#,
        DONE,
        r#"{"type":"response.done","response":{"id":"a","usage":{"total_tokens":7}}}"#,
    ]);
    let (rt, proxy) = runtime(upstream).await;
    let mut client = opened(&proxy).await;
    assert_eq!(answered(&mut client, CREATE).await["response"]["id"], "a");
    publish(&rt, &format!("{USD}\n{PRICE}"));
    assert_eq!(answered(&mut client, CREATE).await["response"]["id"], "b");
    for id in ["b", "a"] {
        assert_eq!(answered(&mut client, AUDIO).await["response"]["id"], id);
        assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, 3_000);
    }
    client.send(WireMessage::Close(None)).await.unwrap();
    until(|| rt.control.request_ids().live() == 0).await;
    assert_eq!(rt.control.quota().standing(RECORD).unwrap().used, 3_000);
}

#[tokio::test]
async fn unpriced_turn_returns_its_minute() {
    let priced = format!("{USD}\n{PRICE}");
    let (rt, proxy) = configured(&priced, sixty_tokens_each(Arc::default())).await;
    let mut client = wreq::Client::new()
        .websocket(format!(
            "ws{}/v1/realtime?model=unknown-price",
            proxy.trim_start_matches("http")
        ))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    publish(&rt, USD);
    assert_eq!(
        answered(&mut client, CREATE).await["error"]["code"],
        "model_not_allowed"
    );
    publish(&rt, &priced);
    assert_eq!(answered(&mut client, CREATE).await["type"], "response.done");
    assert_eq!(
        answered(&mut client, CREATE).await["error"]["code"],
        "rate_limit_exceeded"
    );
}

#[tokio::test]
async fn socket_cap_returns_its_minute() {
    let yaml = "realtime: {max-sockets-per-key: 1}\naccess: {api-keys: [{key: original-key, requests-per-minute: 2}]}";
    let (rt, proxy) = configured(yaml, sixty_tokens_each(Arc::default())).await;
    let mut first = opened(&proxy).await;
    assert_eq!(socket(&proxy, KEY).await.status(), 429);
    first.send(WireMessage::Close(None)).await.unwrap();
    until(|| rt.control.request_ids().live() == 0).await;
    assert_eq!(socket(&proxy, KEY).await.status(), 101);
}

#[tokio::test]
async fn full_pool_returns_its_minute() {
    let yaml = "access: {api-keys: [{key: original-key, requests-per-minute: 1}]}";
    let (rt, proxy) = configured(yaml, sixty_tokens_each(Arc::default())).await;
    let mut waiting = rt.streams().create().unwrap();
    let pin = waiting
        .begin_scratch(rt.streams().capacity_frames() as usize * ck_stream::FRAME_BYTES)
        .unwrap();
    let request = || {
        wreq::Client::new()
            .post(format!("{proxy}/v1/chat/completions"))
            .bearer_auth(KEY)
            .header("content-type", "application/json")
            .body(r#"{"model":"gpt-5","messages":[{"role":"user","content":"hello"}]}"#)
            .send()
    };
    for _ in 0..2 {
        let response = request().await.unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(response.headers()["retry-after"], "1");
    }
    drop(pin);
}

#[tokio::test]
async fn removal_closes_the_socket() {
    let (rt, proxy) = runtime(sixty_tokens_each(Arc::default())).await;
    let mut client = opened(&proxy).await;
    assert_eq!(answered(&mut client, CREATE).await["type"], "response.done");
    rt.store.reconcile(Vec::new());
    assert_eq!(close_code(&mut client).await, 1001);
}

#[tokio::test]
async fn removal_cancels_the_upgrade() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let dialing = entered.clone();
    let upstream = axum::Router::new().fallback(get(move || {
        dialing.notify_one();
        std::future::pending::<axum::http::StatusCode>()
    }));
    let (rt, proxy) = runtime(upstream).await;
    let dial = socket(&proxy, KEY);
    let remove = async {
        entered.notified().await;
        rt.store.reconcile(Vec::new());
    };
    let (response, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(dial, remove) })
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(rt.streams().used_frames(), 0);
}

#[tokio::test]
async fn live_lookup_maps_the_requested_name() {
    for name in ["gpt-realtime-mini", "gpt-4o-realtime-preview", "gpt-realtime-mini-*"] {
        let yaml = format!("access: {{api-keys: [{{key: {KEY}, models: ['{name}']}}]}}");
        let (rt, _) = configured(&yaml, sixty_tokens_each(Arc::default())).await;
        let routing = rt.routing_snapshot();
        let key = routing.view.key(KEY.as_bytes()).unwrap();
        assert!(
            super::super::policy::can_select_live(&rt, &routing, &rt.store.snapshot()[0], key),
            "{name}"
        );
    }
}

#[tokio::test]
async fn limited_audio_cannot_start_an_unadmitted_turn() {
    let (send, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let upstream = axum::Router::new().fallback(get(move |ws: WebSocketUpgrade| {
        let send = send.clone();
        async move {
            ws.on_upgrade(|mut socket| async move {
                while let Some(Ok(Message::Text(text))) = socket.recv().await {
                    send.send(text.to_string()).unwrap();
                }
            })
        }
    }));
    const UPDATE: &str = r#"{ "type":"session.update","session":{"type":"realtime","audio":{"input":{"turn_detection":{"type":"server_vad","create_response":true,"idle_timeout_ms":7000}}}}}"#;
    let (rt, proxy) = runtime(upstream).await;
    for limited in [true, false] {
        if !limited {
            publish(&rt, "access: {api-keys: [original-key]}");
        }
        let mut client = opened(&proxy).await;
        for event in [AUDIO, UPDATE, AUDIO] {
            client.send(WireMessage::text(event)).await.unwrap();
        }
        let mut manual = false;
        let mut audio = 0;
        while audio < 2 {
            let event = tokio::time::timeout(Duration::from_secs(5), seen.recv())
                .await
                .unwrap()
                .unwrap();
            if event == AUDIO {
                assert_eq!(manual, limited);
                audio += 1;
            } else if limited {
                let value: serde_json::Value = serde_json::from_str(&event).unwrap();
                let detection = value.pointer("/session/audio/input/turn_detection").unwrap();
                assert_eq!(detection["type"], "server_vad");
                assert!(detection["idle_timeout_ms"].is_null());
                manual = detection["create_response"] == false;
            } else {
                assert_eq!(event, UPDATE);
            }
        }
        client.send(WireMessage::Close(None)).await.unwrap();
        until(|| rt.control.request_ids().live() == 0).await;
    }
}

#[tokio::test]
async fn adding_a_limit_keeps_client_secret_detection() {
    let upstream = axum::Router::new().fallback(get(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut socket| async move {
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                socket.send(Message::Text(text)).await.unwrap();
            }
        })
    }));
    let (rt, proxy) = configured("access: {api-keys: [original-key]}", upstream).await;
    let issued: serde_json::Value = wreq::Client::new()
        .post(format!("{proxy}/v1/realtime/client_secrets"))
        .bearer_auth(KEY)
        .body(r#"{"session":{"type":"realtime","model":"gpt-realtime","audio":{"input":{"turn_detection":{"type":"semantic_vad","eagerness":"low"}}}}}"#)
        .send().await.unwrap().json().await.unwrap();
    let mut client = socket(&proxy, issued["value"].as_str().unwrap())
        .await
        .into_websocket()
        .await
        .unwrap();
    assert!(matches!(next_data(&mut client).await, WireMessage::Text(text) if text.contains("semantic_vad")));
    publish(&rt, &format!("{USD}\n{PRICE}"));
    let event = answered(&mut client, AUDIO).await;
    assert_eq!(
        event["session"]["audio"]["input"]["turn_detection"],
        serde_json::json!({"type":"semantic_vad","eagerness":"low","create_response":false})
    );
}
