use super::*;

fn answer(id: &str) -> Vec<Value> {
    let thinking = |n| json!({"type":"thinking","thinking":format!("plan {n}"),"signature":format!("sig-{id}-{n}")});
    let search = |n| {
        json!({"type":"server_tool_use","id":format!("srvtoolu_{id}_{n}"),"name":"web_search",
        "caller":{"type":"direct"},"input":{"query":"today's news"}})
    };
    let result = |n| {
        json!({"type":"web_search_tool_result","tool_use_id":format!("srvtoolu_{id}_{n}"),
        "content":[{"type":"web_search_result","url":"https://example.test","title":"News",
            "page_age":null,"encrypted_content":"private-result"}]})
    };
    vec![
        thinking(1),
        search(1),
        result(1),
        thinking(2),
        json!({"type":"text","text":"See "}),
        json!({"type":"text","text":"today's news","citations":[{"type":"web_search_result_location",
            "url":"https://example.test","title":"News","cited_text":"news","encrypted_index":"private-index"}]}),
        json!({"type":"text","text":"."}),
        search(2),
        result(2),
        thinking(3),
        json!({"type":"text","text":"done"}),
    ]
}

/// A call at the end is cut by the output limit, so its block never closes.
fn streamed(blocks: &[Value]) -> Reply {
    let cut = blocks.last().is_some_and(|block| block["type"] == "tool_use");
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant",
        "model":"relay-model","content":[],"usage":{"input_tokens":5,"output_tokens":0}}}),
    ];
    for (index, block) in blocks.iter().enumerate() {
        let mut start = block.clone();
        let mut deltas = Vec::new();
        if let Some(citations) = start.as_object_mut().unwrap().remove("citations") {
            for citation in citations.as_array().unwrap() {
                deltas.push(json!({"type":"citations_delta","citation":citation}));
            }
        }
        for field in ["thinking", "signature", "text", "input"] {
            if let Some(value) = start.get_mut(field) {
                let (kind, name, text) = if field == "input" {
                    (
                        "input_json_delta".to_owned(),
                        "partial_json",
                        std::mem::replace(value, json!({})).to_string(),
                    )
                } else {
                    (
                        format!("{field}_delta"),
                        field,
                        std::mem::replace(value, json!("")).as_str().unwrap().to_owned(),
                    )
                };
                for chunk in text.as_bytes().chunks(6) {
                    deltas.push(json!({"type":kind,(name):std::str::from_utf8(chunk).unwrap()}));
                }
            }
        }
        events.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        for delta in deltas {
            events.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        }
        if cut && index + 1 == blocks.len() {
            events.pop();
        } else {
            events.push(json!({"type":"content_block_stop","index":index}));
        }
    }
    let reason = if cut { "max_tokens" } else { "end_turn" };
    events.push(json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":2}}));
    events.push(json!({"type":"message_stop"}));
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    Reply::sse(body)
}

pub(super) fn public(text: &str) {
    for private in [
        "server_tool_use",
        "web_search_tool_result",
        "private-index",
        "private-result",
    ] {
        assert!(!text.contains(private), "leaked {private}");
    }
}

async fn read_back(router: &axum::Router, response: &Value) {
    let id = response["id"].as_str().unwrap();
    let request = Request::get(format!("/v1/responses/{id}"))
        .header("authorization", "Bearer demo-key")
        .body(Body::empty())
        .unwrap();
    let stored = router.clone().oneshot(request).await.unwrap();
    assert_eq!(stored.status(), StatusCode::OK);
    let bytes = to_bytes(stored.into_body(), 1 << 20).await.unwrap();
    public(std::str::from_utf8(&bytes).unwrap());
    let stored: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stored["output"], response["output"]);
}

async fn chain(socket: bool) {
    let first = answer("first");
    let second = answer("second");
    let upstream = StreamUpstream::start([streamed(&first), streamed(&second), Route::Claude.answer()]).await;
    let (rt, addr, server) = serving(&Route::Claude.config(&upstream)).await;
    let router = crate::router(rt.clone());
    let mut client = if socket {
        Client::Socket(Box::new(connect(addr).await))
    } else {
        Client::Http(router.clone())
    };
    let user = [json!({"role":"user","content":"news"})];
    let response = client.turn(&user, None).await;
    public(&response.to_string());
    assert!(response["output"].to_string().contains("web_search_call"));
    read_back(&router, &response).await;
    let next = client.turn(&user, Some(&response["id"])).await;
    read_back(&router, &next).await;
    client.turn(&user, Some(&next["id"])).await;
    let sent = upstream.captured();
    assert_eq!(sent.len(), 3);
    for (turn, request) in sent.iter().enumerate().skip(1) {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["messages"][1]["content"], json!(first));
        if turn == 2 {
            assert_eq!(body["messages"][3]["content"], json!(second));
        }
    }
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn native_search_http() {
    chain(false).await;
}

#[tokio::test]
async fn native_search_websocket() {
    chain(true).await;
}

#[tokio::test]
async fn buffered_failed_search() {
    let mut blocks = answer("failed");
    blocks[8]["content"] = json!({"type":"web_search_tool_result_error","error_code":"unavailable"});
    blocks[8]["is_error"] = json!(true);
    blocks[1]["input"]["extra"] = json!({"term":"moon"});
    blocks.insert(9, json!({"type":"redacted_thinking","data":"hidden"}));
    // A buffered Responses client still gets a streaming Messages upstream.
    let upstream = StreamUpstream::start([claude_reply(&blocks), Route::Claude.answer()]).await;
    let rt = crate::testing::runtime(&Route::Claude.config(&upstream)).await;
    let router = crate::router(rt.clone());
    let body = json!({"model":"fast","input":"news","store":true,"stream":false,"tools":[{"type":"web_search"}]});
    let (status, text) = post(&router, body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    public(&text);
    let response: Value = serde_json::from_str(&text).unwrap();
    assert!(
        response["output"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "web_search_call" && item["status"] == "failed")
    );
    read_back(&router, &response).await;
    Client::Http(router)
        .turn(&[json!({"role":"user","content":"again"})], Some(&response["id"]))
        .await;
    let body: Value = serde_json::from_slice(&upstream.captured()[1].body).unwrap();
    assert_eq!(body["messages"][1]["content"], json!(blocks));
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn a_call_cut_after_a_search_is_left_out() {
    for kept in [answer("cut"), answer("cut")[..3].to_vec()] {
        let call = json!({"type":"tool_use","id":"toolu_1","name":"write_file","input":{"path":"story.txt"}});
        let blocks = [kept.clone(), vec![call]].concat();
        let upstream = StreamUpstream::start([streamed(&blocks), Route::Claude.answer()]).await;
        let rt = crate::testing::runtime(&Route::Claude.config(&upstream)).await;
        let router = crate::router(rt.clone());
        let body = json!({"model":"fast","input":"news","store":true,"stream":false,"tools":[{"type":"web_search"},
            {"type":"function","name":"write_file","parameters":{"type":"object"}}]});
        let (status, text) = post(&router, body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let response: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(response["status"], "incomplete", "{text}");
        Client::Http(router)
            .turn(&[json!({"role":"user","content":"again"})], Some(&response["id"]))
            .await;
        let body: Value = serde_json::from_slice(&upstream.captured()[1].body).unwrap();
        assert_eq!(body["messages"][1]["content"], json!(kept));
        rt.finish_shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn search_only_returns_to_its_key() {
    let upstream = StreamUpstream::start([
        streamed(&answer("stored")),
        Route::Claude.answer(),
        Route::Codex.answer(),
        Route::Claude.answer(),
    ])
    .await;
    let config = format!(
        "{}    - {{base-url: '{}', keys: [{{api-key: other}}], models: [{{name: relay-model, alias: other}}]}}\n  codex:\n    - {{base-url: '{}/v1', keys: [{{api-key: fixture}}], models: [{{name: gpt-5.4, alias: codex}}]}}\n",
        Route::Claude.config(&upstream),
        upstream.url(),
        upstream.url()
    );
    let rt = crate::testing::runtime(&config).await;
    let router = crate::router(rt.clone());
    let mut client = Client::Http(router.clone());
    let user = [json!({"role":"user","content":"news"})];
    let first = client.turn(&user, None).await;
    for model in ["other", "codex"] {
        client.send(model, &user, Some(&first["id"])).await;
    }
    let mut input = user.to_vec();
    input.extend_from_slice(first["output"].as_array().unwrap());
    input.extend_from_slice(&user);
    let (status, text) = post(
        &router,
        json!({"model":"fast","input":input,"store":false,"stream":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.requests(), 4);
    for (i, request) in upstream.captured().iter().enumerate().skip(1) {
        let body = std::str::from_utf8(&request.body).unwrap();
        public(body);
        assert!(!body.contains("sig-stored-2"));
        assert!(body.contains("done"), "{body}");
        assert_eq!(body.contains("web_search_call"), i == 2, "{body}");
    }
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn large_results_under_metadata_limit() {
    let mut blocks = answer("large");
    for i in [2, 8] {
        blocks[i]["content"][0]["encrypted_content"] = json!("x".repeat(3 << 19));
    }
    let upstream = StreamUpstream::start([streamed(&blocks), Route::Claude.answer(), Route::Claude.answer()]).await;
    let mut cfg = ck_stream::Config::from_environment().unwrap();
    cfg.max_metadata_bytes = 1 << 20;
    cfg.pool_bytes = Some(96 << 20);
    let clock = std::sync::Arc::new(ck_stream::ManualClock::default());
    let store = ck_stream::Store::with_clock(cfg, clock.clone()).unwrap();
    let rt = crate::testing::runtime_with_streams(&Route::Claude.config(&upstream), store).await;
    let mut client = Client::Http(crate::router(rt.clone()));
    let user = [json!({"role":"user","content":"news"})];
    let first = client.turn(&user, None).await;
    let second = client.turn(&user, Some(&first["id"])).await;
    client.turn(&user, Some(&second["id"])).await;
    for request in upstream.captured().iter().skip(1) {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body["messages"][1]["content"].as_array().unwrap() == &blocks);
    }
    clock.advance(std::time::Duration::from_secs(61 * 60));
    rt.streams.tick().unwrap();
    rt.streams.tick().unwrap();
    assert_eq!(rt.streams.used_frames(), 0);
    assert_eq!(rt.streams.used_metadata_bytes(), 0);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn parallel_searches_keep_result_order() {
    let mut blocks = answer("parallel");
    let call = blocks.remove(7);
    blocks.insert(2, call);
    let result = blocks.remove(8);
    blocks.insert(3, result);
    blocks.insert(
        6,
        json!({"type":"tool_use","id":"toolu_1","name":"lookup","input":{"where":"here"},"caller":{"type":"direct"}}),
    );
    let upstream = StreamUpstream::start([streamed(&blocks), Route::Claude.answer()]).await;
    let rt = crate::testing::runtime(&Route::Claude.config(&upstream)).await;
    let mut client = Client::Http(crate::router(rt.clone()));
    let user = [json!({"role":"user","content":"news"})];
    let first = client.turn(&user, None).await;
    // Text and a search follow the client's call; its result still goes before the reminder.
    let next = [
        json!({"role":"developer","content":"be brief"}),
        json!({"type":"function_call_output","call_id":"toolu_1","output":"found"}),
    ];
    client.turn(&next, Some(&first["id"])).await;
    let body: Value = serde_json::from_slice(&upstream.captured()[1].body).unwrap();
    assert_eq!(body["messages"][1]["content"], json!(blocks));
    assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result", "{body}");
    rt.finish_shutdown().await.unwrap();
}
