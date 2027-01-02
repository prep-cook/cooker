use super::*;

const PREFIX: &str = r#"{"query":"unfinished"#;
const BEFORE: &str = "Let me check.";

fn search(kind: &str) -> Value {
    json!({"type":kind,"id":"srvtoolu_cut","name":"web_search","input":{}})
}

fn search_reply(kind: &str, fragments: &[&str], reason: Option<&str>, stopped: bool) -> Reply {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_cut","type":"message","role":"assistant",
            "model":NEW,"content":[],"usage":{"input_tokens":5,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"ping"}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":BEFORE}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":search(kind)}),
    ];
    events.extend(fragments.iter().map(|fragment| {
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":fragment}})
    }));
    if stopped {
        events.push(json!({"type":"content_block_stop","index":1}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"input_tokens":5,"output_tokens":32}}));
    events.push(json!({"type":"message_stop"}));
    Reply::sse(
        events
            .iter()
            .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
            .collect::<String>(),
    )
}

fn events(body: &str) -> impl Iterator<Item = Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
}

async fn observing_gateway(
    upstream: &StreamUpstream,
) -> (
    std::sync::Arc<crate::Runtime>,
    SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (rt, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\napi-keys:\n  claude:\n    - {{base-url: '{}', keys: [{{api-key: fixture, native-tool-search: true}}]}}\n",
        upstream.url()
    ))
    .await;
    crate::install_registry(&rt);
    rt.usage_queue().configure(true, &rt.config());
    (rt, addr, server)
}

async fn responses_cut_search(stream: bool) {
    let upstream = StreamUpstream::start([
        search_reply("server_tool_use", &[""], Some("max_tokens"), false),
        Reply::sse(SSE),
    ])
    .await;
    let (rt, addr, server) = observing_gateway(&upstream).await;
    let mut body = Client::Responses.body(NEW, stream, &json!({"max_output_tokens":32,"store":true}));
    body["tools"] = json!([{"type":"web_search"}]);
    let (status, text) = Client::Responses.post_body(addr, NEW, stream, &body).await;
    assert_eq!(status, 200, "{text}");
    let answer = if stream {
        let events = events(&text).collect::<Vec<_>>();
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "response.output_text.delta" && e["delta"] == BEFORE),
            "{text}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "response.output_item.done" && e["item"]["status"] == "failed"),
            "{text}"
        );
        assert!(
            !events.iter().any(|e| e["type"] == "response.web_search_call.completed"),
            "{text}"
        );
        let terminal = events.last().unwrap();
        assert_eq!(terminal["type"], "response.incomplete", "{text}");
        terminal["response"].clone()
    } else {
        serde_json::from_str(&text).unwrap()
    };
    assert_eq!(answer["status"], "incomplete", "{answer}");
    assert_eq!(answer["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(answer["output"][0]["content"][0]["text"], BEFORE);
    let search = &answer["output"][1];
    assert_eq!(search["type"], "web_search_call");
    assert_eq!(search["status"], "failed");
    assert_eq!(search["action"], json!({"type":"search"}));
    assert_eq!(answer["usage"]["input_tokens"], 5);
    assert_eq!(answer["usage"]["output_tokens"], 32);

    let next = json!({"model":NEW,"input":"again","previous_response_id":answer["id"]});
    let (status, text) = Client::Responses.post_body(addr, NEW, false, &next).await;
    assert_eq!(status, 200, "{text}");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 2);
    let first: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(first["tools"][0]["name"], "web_search", "{first}");
    assert_eq!(first["stream"], true);
    let next: Value = serde_json::from_slice(&sent[1].body).unwrap();
    let messages = next["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{next}");
    assert_eq!(messages[1]["content"], json!([{"type":"text","text":BEFORE}]), "{next}");
    let usage: Vec<Value> = rt
        .usage_queue()
        .pop_oldest(10)
        .iter()
        .map(|r| serde_json::from_slice(r).unwrap())
        .collect();
    assert_eq!(usage.len(), 2, "{usage:?}");
    assert_eq!(
        usage.iter().filter(|r| r["tokens"]["total_tokens"] == 37).count(),
        1,
        "{usage:?}"
    );
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn responses_keeps_a_streamed_cut_search() {
    responses_cut_search(true).await;
}

#[tokio::test]
async fn responses_keeps_a_buffered_cut_search() {
    responses_cut_search(false).await;
}

async fn translated_cut_search(client: Client) {
    let upstream =
        StreamUpstream::start((0..2).map(|_| search_reply("server_tool_use", &[""], Some("max_tokens"), false))).await;
    let (addr, server) = gateway(&upstream).await;
    for stream in [false, true] {
        let mut body = client.body(NEW, stream, &json!({}));
        if client == Client::Chat {
            body["web_search_options"] = json!({});
            if stream {
                body["stream_options"] = json!({"include_usage":true});
            }
        } else {
            body["tools"] = json!([{"googleSearch":{}}]);
        }
        let (status, text) = client.post_body(addr, NEW, stream, &body).await;
        assert_eq!(status, 200, "{client:?} {stream}: {text}");
        let values = if stream {
            events(&text).collect()
        } else {
            vec![serde_json::from_str(&text).unwrap()]
        };
        if client == Client::Chat {
            let part = if stream { "delta" } else { "message" };
            assert!(
                values.iter().any(|v| v["choices"][0][part]["content"] == BEFORE),
                "{text}"
            );
            assert!(
                values.iter().any(|v| v["choices"][0]["finish_reason"] == "length"),
                "{text}"
            );
            assert!(values.iter().any(|v| v["usage"]["total_tokens"] == 37), "{text}");
            assert!(!text.contains("tool_calls"), "{text}");
        } else {
            assert!(
                values
                    .iter()
                    .any(|v| v["candidates"][0]["content"]["parts"][0]["text"] == BEFORE),
                "{text}"
            );
            assert!(
                values
                    .iter()
                    .any(|v| v["candidates"][0]["finishReason"] == "MAX_TOKENS"),
                "{text}"
            );
            assert!(
                values.iter().any(|v| v["usageMetadata"]["totalTokenCount"] == 37),
                "{text}"
            );
            assert!(
                !text.contains("groundingMetadata") && !text.contains("functionCall"),
                "{text}"
            );
        }
    }
    server.abort();
}

#[tokio::test]
async fn chat_keeps_text_and_usage_at_the_search_cut() {
    translated_cut_search(Client::Chat).await;
}

#[tokio::test]
async fn gemini_keeps_text_and_usage_at_the_search_cut() {
    translated_cut_search(Client::Gemini).await;
}

#[tokio::test]
async fn messages_keeps_a_cut_search() {
    let upstream = StreamUpstream::start([
        Reply::json(
            json!({"id":"msg_cut","type":"message","role":"assistant","model":NEW,"content":[
            {"type":"text","text":BEFORE},search("server_tool_use")],"stop_reason":"max_tokens",
            "usage":{"input_tokens":5,"output_tokens":32}})
            .to_string(),
        ),
        search_reply("server_tool_use", &[""], Some("max_tokens"), false),
    ])
    .await;
    let (addr, server) = gateway(&upstream).await;
    for stream in [false, true] {
        let (status, text) = Client::Claude.post(addr, NEW, stream, &json!({"max_tokens":32})).await;
        assert_eq!(status, 200, "{text}");
        if stream {
            let events: Vec<_> = events(&text).collect();
            assert!(events.iter().any(|e| e["delta"]["text"] == BEFORE), "{text}");
            let names: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
            assert_eq!(
                &names[4..],
                [
                    "content_block_start",
                    "content_block_stop",
                    "message_delta",
                    "message_stop"
                ],
                "{text}"
            );
            assert_eq!(events[5]["index"], 1, "{text}");
            assert!(
                events
                    .iter()
                    .any(|e| e["delta"]["stop_reason"] == "max_tokens" && e["usage"]["output_tokens"] == 32),
                "{text}"
            );
            assert_eq!(events.last().unwrap()["type"], "message_stop", "{text}");
        } else {
            let answer: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(answer["content"][0]["text"], BEFORE);
            assert_eq!(answer["content"][1], search("server_tool_use"));
            assert_eq!(answer["stop_reason"], "max_tokens");
            assert_eq!(answer["usage"]["output_tokens"], 32);
        }
    }
    server.abort();
}

#[tokio::test]
async fn invalid_search_and_function_input_still_fail() {
    let upstream = StreamUpstream::start([
        search_reply("server_tool_use", &[PREFIX], Some("end_turn"), true),
        search_reply("server_tool_use", &[PREFIX], None, true),
        search_reply("server_tool_use", &["{", "!"], Some("max_tokens"), false),
        search_reply("tool_use", &[PREFIX], Some("tool_use"), true),
    ])
    .await;
    let (rt, addr, server) = observing_gateway(&upstream).await;
    for _ in 0..4 {
        let (status, text) = Client::Responses.post(addr, NEW, false, &json!({})).await;
        assert_eq!(status, 502, "{text}");
        let answer: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["error"]["message"], "Invalid boundary input");
    }
    assert_eq!(upstream.requests(), 4);
    let records = rt.usage_queue().pop_oldest(10);
    assert_eq!(records.len(), 4);
    for record in records {
        let record: Value = serde_json::from_slice(&record).unwrap();
        assert_eq!(
            record["tokens"]["output_tokens"].as_u64().unwrap_or_default(),
            0,
            "{record}"
        );
    }
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}
