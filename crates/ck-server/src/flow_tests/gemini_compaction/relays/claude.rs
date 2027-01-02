use super::super::super::{responses_count::claude_loopback, websocket_drain::connect};
use super::*;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::Message;

const OLD: &str = "claude-haiku-4-5-20251001";
const NATIVE: &str = "claude-sonnet-4-6";

async fn key(upstream: &StreamUpstream, model: &str) -> (Arc<Runtime>, tokio::task::JoinHandle<()>) {
    let mut rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  claude:\n    - {{keys: [{{api-key: fixture}}], models: [{{name: {model}, alias: {ALIAS}}}]}}\n"
    )).await;
    let tls = claude_loopback(&mut rt, upstream).await;
    (rt, tls)
}

fn block() -> Value {
    json!({"type":"compaction","content":SUMMARY,"signature":"c2ln"})
}

fn answer_for(model: &str) -> Reply {
    let mut reply = Route::Messages.summary();
    reply["model"] = json!(model);
    if model == NATIVE {
        reply["content"] = json!([block()]);
        reply["stop_reason"] = json!("compaction");
        reply["usage"] = json!({"input_tokens":0,"output_tokens":0,"iterations":[
            {"type":"compaction","input_tokens":3,"cache_read_input_tokens":2,"output_tokens":2}]});
    }
    Reply::json(reply.to_string())
}

#[tokio::test]
async fn triggers_and_endpoint_use_the_upstream_model() {
    for model in [NATIVE, OLD] {
        let upstream = StreamUpstream::start([
            answer_for(model),
            answer_for(model),
            answer_for(model),
            Route::Messages.next_reply(),
            Reply::json(r#"{"input_tokens":9}"#),
        ])
        .await;
        let (rt, tls) = key(&upstream, model).await;
        let (status, body) = post(&rt, RESPONSES, relay_trigger(false)).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
        let object = if model == NATIVE {
            "response"
        } else {
            "response.compaction"
        };
        check_summary(serde_json::from_str(&body).unwrap(), object);
        let (status, body) = post(&rt, RESPONSES, relay_trigger(true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let item = check_stream(&body);
        let (status, body) = post(&rt, COMPACT, json!({"model":ALIAS,"input":"history"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        check_summary(serde_json::from_str(&body).unwrap(), "response.compaction");
        for path in [RESPONSES, COUNT] {
            let request = json!({"model":ALIAS,"input":[item,{"role":"user","content":"next"}]});
            let (status, body) = post(&rt, path, request).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        }
        tls.abort();
        let _ = tls.await;
        let sent = upstream.captured();
        assert_eq!(sent.len(), 5);
        for captured in &sent[..3] {
            if model == NATIVE {
                assert_eq!(captured.body, sent[2].body);
                let body: Value = serde_json::from_slice(&captured.body).unwrap();
                assert_eq!(body["compaction"], json!({"type":"summarize"}));
                assert!(
                    captured
                        .header("anthropic-beta")
                        .unwrap()
                        .contains("compact-2026-09-04")
                );
            } else {
                Route::Messages.assert_upload(captured);
            }
        }
        for captured in &sent[3..] {
            let body: Value = serde_json::from_slice(&captured.body).unwrap();
            if model == NATIVE {
                assert_eq!(body["messages"][0]["content"][0], block(), "{body}");
            } else {
                assert!(body["system"].to_string().contains(SUMMARY), "{body}");
            }
        }
    }
}

fn assert_continuation(upstream: &StreamUpstream, model: &str) {
    let sent = upstream.captured();
    assert_eq!(sent.len(), 2);
    let body: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    if model == NATIVE {
        assert_eq!(messages.len(), 2, "{body}");
        assert_eq!(messages[0]["content"][0], block());
    } else {
        assert_eq!(messages.len(), 1, "{body}");
        assert!(body["system"].to_string().contains(SUMMARY), "{body}");
    }
    assert!(messages.last().unwrap()["content"].to_string().contains("next"));
}

#[tokio::test]
async fn stored_trigger_continues_by_id() {
    for model in [NATIVE, OLD] {
        let upstream = StreamUpstream::start([answer_for(model), Route::Messages.next_reply()]).await;
        let (rt, tls) = key(&upstream, model).await;
        let mut request = relay_trigger(false);
        request["store"] = json!(true);
        let (status, body) = post(&rt, RESPONSES, request).await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
        let result: Value = serde_json::from_str(&body).unwrap();
        let next = json!({"model":ALIAS,"previous_response_id":result["id"].as_str().unwrap(),"input":"next"});
        let (status, body) = post(&rt, RESPONSES, next).await;
        tls.abort();
        let _ = tls.await;
        assert_eq!(status, StatusCode::OK, "{model}: {body}");
        assert_continuation(&upstream, model);
    }
}

#[tokio::test]
async fn websocket_trigger_continues_by_id() {
    for model in [OLD, NATIVE] {
        let upstream = StreamUpstream::start([answer_for(model), Route::Messages.next_reply()]).await;
        let (rt, tls) = key(&upstream, model).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(axum::serve(listener, crate::router(rt)).into_future());
        let mut socket = connect(addr).await;
        let mut request = relay_trigger(true);
        for _ in 0..2 {
            request["type"] = json!("response.create");
            request["store"] = json!(false);
            socket.send(Message::text(request.to_string())).await.unwrap();
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let event: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                match event["type"].as_str().unwrap() {
                    "response.completed" => {
                        let id = event["response"]["id"].as_str().unwrap();
                        request = json!({"model":ALIAS,"previous_response_id":id,"input":"next"});
                        break;
                    }
                    "error" | "response.failed" => panic!("{model}: {event}"),
                    _ => {}
                }
            }
        }
        socket.close(None).await.unwrap();
        server.abort();
        let _ = server.await;
        tls.abort();
        let _ = tls.await;
        assert_continuation(&upstream, model);
    }
}

async fn native_trigger_with(options: Value) {
    let upstream = StreamUpstream::start([answer_for(NATIVE)]).await;
    let (rt, tls) = key(&upstream, NATIVE).await;
    let mut request = relay_trigger(false);
    request
        .as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    let (status, body) = post(&rt, RESPONSES, request).await;
    tls.abort();
    let _ = tls.await;
    assert_eq!(status, StatusCode::OK, "{body}");
    check_summary(serde_json::from_str(&body).unwrap(), "response");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 1);
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["compaction"], json!({"type":"summarize"}));
    for field in ["tools", "tool_choice", "output_config", "response_format"] {
        assert!(body.get(field).is_none(), "{body}");
    }
}

#[tokio::test]
async fn native_trigger_ignores_answer_format() {
    native_trigger_with(json!({"text":{"format":{"type":"json_object"}}})).await;
}

#[tokio::test]
async fn native_trigger_ignores_tool_controls() {
    native_trigger_with(json!({"tool_choice":"required", "parallel_tool_calls":false})).await;
    native_trigger_with(json!({"tools":[{"type":"file_search","vector_store_ids":["fixture"]}]})).await;
}

#[tokio::test]
async fn native_model_expands_local_summaries_for_generation_and_count() {
    let item = gemini_item().await;
    let upstream = StreamUpstream::start([Route::Messages.next_reply(), Reply::json(r#"{"input_tokens":9}"#)]).await;
    let (rt, tls) = key(&upstream, NATIVE).await;
    for path in [RESPONSES, COUNT] {
        let request = json!({"model":ALIAS,"input":[item,{"role":"user","content":"next"}]});
        let (status, body) = post(&rt, path, request).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    tls.abort();
    let _ = tls.await;
    let sent = upstream.captured();
    assert_eq!(sent.len(), 2);
    for captured in sent {
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        assert!(body["system"].to_string().contains(GEMINI_TEXT), "{body}");
    }
}

#[tokio::test]
async fn older_model_rejects_an_empty_summary() {
    let mut reply = Route::Messages.summary();
    reply["content"][0]["text"] = json!(" ");
    let upstream = StreamUpstream::start([Reply::json(reply.to_string())]).await;
    let (rt, tls) = key(&upstream, OLD).await;
    let (status, body) = post(&rt, COMPACT, json!({"model":ALIAS,"input":"history"})).await;
    tls.abort();
    let _ = tls.await;
    assert!(status.is_server_error(), "{status}: {body}");
    assert!(!body.contains("encrypted_content"));
    Route::Messages.assert_upload(&upstream.captured()[0]);
}

#[tokio::test]
async fn sign_in_cloaks_the_summary_request() {
    let upstream = StreamUpstream::start([answer_for(OLD)]).await;
    let mut rt = crate::testing::runtime("access: {api-keys: [demo-key]}\n").await;
    let tls = claude_loopback(&mut rt, &upstream).await;
    let login = json!({"type":"claude","access_token":"sk-ant-oat-fake","expired":"2099-01-01T00:00:00Z",
        "account_uuid":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","claude_device_ids":["a".repeat(64)]});
    let auth = &rt.config().auth_dir;
    let credential = ck_provider::credentials::from_file(auth, &auth.join("claude.json"), login.to_string().as_bytes());
    assert!(rt.store().add_runtime(credential.unwrap().unwrap()));
    let mut request = trigger(false);
    request["model"] = json!(OLD);
    let (status, body) = post(&rt, RESPONSES, request).await;
    tls.abort();
    let _ = tls.await;
    assert_eq!(status, StatusCode::OK, "{body}");
    check_summary(serde_json::from_str(&body).unwrap(), "response.compaction");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 1);
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(
        body["system"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("x-anthropic-billing-header:")
    );
    assert_eq!(
        body["system"][1]["text"],
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
    assert!(
        body["messages"]
            .to_string()
            .contains("Please provide a concise and comprehensive summary")
    );
    assert!(body.get("compaction").is_none());
}
