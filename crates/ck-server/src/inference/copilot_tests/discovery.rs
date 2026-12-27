use super::*;

const FIRST: &str = "copilot-7.json";
const SECOND: &str = "copilot-8.json";
const OTHER: &str = "copilot/claude-sonnet-5";

fn directory() -> Reply {
    json_reply(
        200,
        json!({"data":[
            {"id":"unknown","supported_endpoints":["/responses"]},
            {"id":"claude-sonnet-5","policy":{"state":"disabled"}},
            {"id":"gemini-4-carbon","model_picker_enabled":false},
            {"id":"gemini-helium","capabilities":{"type":"embeddings"}},
            {"id":"kimi-k3","supported_endpoints":["/unsupported"]},
            {"id":"gpt-5.3-codex","supported_endpoints":[]},
            {"id":"mai-code-2","capabilities":{"limits":{"max_output_tokens":"broken"}}},
            7,
            {"id":"gemini-4-argon","name":"Custom","model_picker_enabled":true,"policy":{"state":"enabled"},
             "supported_endpoints":["/v1/messages","/chat/completions","/responses"],
             "capabilities":{"type":"chat","supports":{"vision":true,"reasoning_effort":["low","high"]},
                "limits":{"max_context_window_tokens":8192,"max_prompt_tokens":6144,"max_output_tokens":2048}}}
        ]}),
    )
}

async fn until(mut check: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("model refresh");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_filters_the_list_and_prefers_the_clients_endpoint() {
    let server = Server::new(HOST, |path, _, body| {
        if path == "/models" {
            directory()
        } else {
            endpoints::reply(path, body)
        }
    })
    .await;
    let rt = &server.rt;
    assert_eq!(rt.registry().client_models(FIRST).count(), 32);
    rt.start_capability_probes();
    until(|| rt.registry().client_models(FIRST).count() == 1).await;
    let model = rt.registry().client_model(FIRST, MODEL).unwrap();
    assert_eq!(model.display_name, "Custom");
    assert_eq!(model.supported_input_modalities, ["text", "image"]);
    assert_eq!(
        (model.context_length, model.input_token_limit, model.output_token_limit),
        (8192, 6144, 2048)
    );
    assert_eq!(model.thinking.as_ref().unwrap().levels, ["low", "high"]);
    let expected = ["/chat/completions", "/responses", "/v1/messages", "/responses"];
    for ((path, mut body), expected) in requests(MODEL, false).into_iter().zip(expected) {
        if path == CHAT {
            body["reasoning_effort"] = json!("medium");
        }
        let (status, text) = server.post(&path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        let seen = server.seen.lock().unwrap();
        let sent = seen.last().unwrap();
        assert_eq!(sent.path, expected, "{path}");
        if path == CHAT {
            assert_eq!(sent.body["reasoning_effort"], "low");
        }
    }
    rt.clone().finish_shutdown().await.unwrap();
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen[0].headers["authorization"], "Bearer fake-token");
    assert_eq!(seen[0].headers["copilot-integration-id"], "copilot-sdk");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_login_has_its_own_models_and_never_borrows_anothers() {
    let server = Server::new(HOST, |path, n, body| match path {
        "/models" if n == 0 => directory(),
        "/models" => json_reply(200, json!({"data":[{"id":"claude-sonnet-5"}]})),
        _ => endpoints::reply(path, body),
    })
    .await;
    let rt = &server.rt;
    rt.start_capability_probes();
    until(|| rt.registry().client_models(FIRST).count() == 1).await;
    let first = rt.store().get(FIRST).unwrap().as_ref().clone();
    let mut second = first.clone();
    second.id = SECOND.into();
    second.metadata.insert("access_token".into(), json!("fake-second"));
    second
        .metadata
        .insert("refresh_token".into(), json!("fake-second-login"));
    rt.store().reconcile(vec![first, second]);
    until(|| rt.registry().client_models(SECOND).count() == 1).await;
    let registry = rt.registry();
    assert!(!registry.client_supports(FIRST, OTHER));
    assert!(!registry.client_supports(SECOND, MODEL));
    for model in [MODEL, OTHER] {
        let mut body = chat("hi");
        body["model"] = json!(model);
        let (status, text) = server.post(CHAT, body).await;
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
    }
    rt.clone().finish_shutdown().await.unwrap();
    let seen = server.seen.lock().unwrap();
    let requests: Vec<_> = seen
        .iter()
        .map(|s| (s.path.as_str(), s.headers["authorization"].to_str().unwrap()))
        .collect();
    assert_eq!(
        requests,
        [
            ("/models", "Bearer fake-token"),
            ("/models", "Bearer fake-second"),
            ("/chat/completions", "Bearer fake-token"),
            ("/v1/messages", "Bearer fake-second")
        ]
    );
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_previous_directory_and_retries() {
    let server = Server::new(HOST, |path, n, body| match path {
        "/models" if n == 0 => directory(),
        "/models" if n == 1 => json_reply(401, json!({})),
        "/models" => json_reply(200, json!({"data":[]})),
        _ => endpoints::reply(path, body),
    })
    .await;
    let rt = &server.rt;
    rt.start_capability_probes();
    until(|| rt.registry().client_models(FIRST).count() == 1).await;
    let tick = |seconds| async move {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::time::resume();
    };
    tick(3 * 3600 + 1).await;
    until(|| server.seen.lock().unwrap().len() >= 2).await;
    let (status, text) = server.post(CHAT, chat("hi")).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(rt.registry().client_models(FIRST).count(), 1);
    tick(5 * 60 + 1).await;
    until(|| !rt.registry().has_client(FIRST)).await;
    rt.clone().finish_shutdown().await.unwrap();
    assert_eq!(server.seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn discovery_skips_expired_tokens_and_reads_again_on_renewal() {
    let server = Server::new(HOST, |_, n, _| match n {
        0 => directory(),
        _ => json_reply(200, json!({"data":[]})),
    })
    .await;
    let rt = &server.rt;
    let mut first = rt.store().get(FIRST).unwrap().as_ref().clone();
    let mut second = first.clone();
    second.id = SECOND.into();
    second.metadata.insert("access_token".into(), json!("fake-second"));
    second
        .metadata
        .insert("refresh_token".into(), json!("fake-second-login"));
    first.metadata.insert("expired".into(), json!("2000-01-01T00:00:00Z"));
    rt.store().reconcile(vec![first.clone(), second.clone()]);
    rt.start_capability_probes();
    until(|| rt.registry().client_models(SECOND).count() == 1).await;
    assert_eq!(server.seen.lock().unwrap().len(), 1);

    second.metadata.insert("access_token".into(), json!("fake-renewed"));
    rt.store().reconcile(vec![first, second]);
    until(|| !rt.registry().has_client(SECOND)).await;
    rt.clone().finish_shutdown().await.unwrap();
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].headers["authorization"], "Bearer fake-second");
    assert_eq!(seen[1].headers["authorization"], "Bearer fake-renewed");
}

#[tokio::test]
async fn adaptive_models_convert_a_manual_budget_to_effort() {
    let server = Server::new(HOST, |path, _, body| {
        if path == "/models" {
            json_reply(
                200,
                json!({"data":[{"id":"claude-sonnet-5","capabilities":{"supports":{
                    "adaptive_thinking":true,"min_thinking_budget":1024,"max_thinking_budget":8192
                }}}]}),
            )
        } else {
            endpoints::reply(path, body)
        }
    })
    .await;
    let rt = &server.rt;
    rt.start_capability_probes();
    until(|| rt.registry().client_models(FIRST).count() == 1).await;
    let body = json!({"model":OTHER,"messages":[{"role":"user","content":"hi"}],"max_tokens":4096,
        "thinking":{"type":"enabled","budget_tokens":2048}});
    let (status, text) = server.post("/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    rt.clone().finish_shutdown().await.unwrap();
    let seen = server.seen.lock().unwrap();
    let sent = &seen.last().unwrap().body;
    assert_eq!(sent["thinking"]["type"], "adaptive");
    assert!(sent["thinking"].get("budget_tokens").is_none());
    assert_eq!(sent["output_config"]["effort"], "medium");
}

#[tokio::test]
async fn only_buffered_messages_use_the_non_streaming_limit() {
    let server = Server::new(HOST, |path, _, body| {
        if path == "/models" {
            json_reply(
                200,
                json!({"data":[{"id":"claude-sonnet-5","capabilities":{"limits":{
                    "max_output_tokens":64000,"max_non_streaming_output_tokens":12000
                }}}]}),
            )
        } else {
            endpoints::reply(path, body)
        }
    })
    .await;
    let rt = &server.rt;
    let mut body = chat("hi");
    body["model"] = json!(OTHER);
    let (status, text) = server.post(CHAT, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(server.seen.lock().unwrap()[0].body["max_tokens"], 16000);
    rt.start_capability_probes();
    until(|| rt.registry().client_models(FIRST).count() == 1).await;
    for (stream, explicit, expected) in [
        (false, None, 12000),
        (true, None, 64000),
        (false, Some(12000), 12000),
        (true, Some(12001), 12001),
    ] {
        let mut request = body.clone();
        request["stream"] = json!(stream);
        if let Some(n) = explicit {
            request["max_completion_tokens"] = json!(n);
        }
        let (status, text) = server.post(CHAT, request).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(server.seen.lock().unwrap().last().unwrap().body["max_tokens"], expected);
    }
    body["max_tokens"] = json!(12001);
    let (status, text) = server.post("/v1/messages", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["error"]["message"],
        "copilot: max_tokens exceeds this model's non-streaming limit of 12000; lower max_tokens or enable streaming"
    );
    rt.clone().finish_shutdown().await.unwrap();
    assert_eq!(server.seen.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn messages_add_breakpoints_only_without_a_cache_policy() {
    let server = Server::new(HOST, |path, _, body| endpoints::reply(path, body)).await;
    let translated = json!({"model":OTHER,"messages":[
        {"role":"system","content":"prefix"},{"role":"user","content":"hi"}]});
    let native = json!({"model":OTHER,"max_tokens":128,"system":[
        {"type":"text","text":"prefix","cache_control":{"type":"ephemeral","ttl":"1h"}}],
        "messages":[{"role":"user","content":"hi"}]});
    for (path, request) in [(CHAT, translated), ("/v1/messages", native)] {
        let (status, text) = server.post(path, request).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    let seen = server.seen.lock().unwrap();
    let sent = &seen[0].body;
    assert_eq!(sent["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(sent["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
    let sent = &seen[1].body;
    assert_eq!(sent["system"][0]["cache_control"]["ttl"], "1h");
    assert!(!sent["messages"].to_string().contains("cache_control"));
}
