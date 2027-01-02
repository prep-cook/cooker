//! Compare the actual upstream requests for expanded and client-supplied histories.
use super::stream_upstream::{Reply, StreamUpstream};
use super::{serving, websocket_drain::connect};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tower::ServiceExt as _;

#[derive(Clone, Copy)]
enum Route {
    Codex,
    Gemini,
    Claude,
    Chat,
}

impl Route {
    fn config(self, upstream: &StreamUpstream) -> String {
        let (provider, model, suffix) = match self {
            Self::Codex => ("codex", "gpt-5.4", "/v1"),
            Self::Gemini => ("gemini", "gemini-2.5-pro", ""),
            Self::Claude => ("claude", "relay-model", ""),
            Self::Chat => ("openai-compatibility", "chat-model", "/v1"),
        };
        let name = if matches!(self, Self::Chat) { "name: chat, " } else { "" };
        format!(
            "access: {{api-keys: [demo-key]}}\nresponses: {{native-continuation-exclude: ['*']}}\napi-keys:\n  {provider}:\n    - {{{name}base-url: '{}{suffix}', keys: [{{api-key: fixture}}], models: [{{name: {model}, alias: fast}}]}}\n",
            upstream.url()
        )
    }

    fn answer(self) -> Reply {
        match self {
            Self::Codex => codex_reply(
                json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"ok","annotations":[]}]}),
            ),
            Self::Gemini => Reply::sse(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            ),
            Self::Chat => Reply::sse(concat!(
                "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"chat-model\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )),
            Self::Claude => Reply::sse(concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"relay-model\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            )),
        }
    }
}

fn codex_reply(item: Value) -> Reply {
    codex_output(json!([item]))
}

fn codex_output(items: Value) -> Reply {
    let mut response =
        json!({"id":"resp_1","object":"response","created_at":1,"model":"gpt-5.4","status":"in_progress","output":[]});
    let start = json!({"type":"response.created","response":response});
    response["status"] = json!("completed");
    response["output"] = items;
    let end = json!({"type":"response.completed","response":response});
    Reply::sse(format!("data: {start}\n\ndata: {end}\n\n"))
}

async fn post(router: &axum::Router, body: Value) -> (StatusCode, String) {
    let request = Request::post("/v1/responses")
        .header("authorization", "Bearer demo-key")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

enum Client {
    Http(axum::Router),
    Socket(Box<WebSocketStream<tokio::net::TcpStream>>),
}

impl Client {
    async fn turn(&mut self, input: &[Value], previous: Option<&Value>) -> Value {
        self.send("fast", input, previous).await
    }

    async fn send(&mut self, model: &str, input: &[Value], previous: Option<&Value>) -> Value {
        let mut body =
            json!({"model":model, "input":input, "prompt_cache_key":"continue-test", "store":true, "stream":true});
        if let Some(id) = previous {
            body["previous_response_id"] = id.clone();
        }
        match self {
            Self::Http(router) => {
                let (status, text) = post(router, body).await;
                assert_eq!(status, StatusCode::OK, "{text}");
                search::public(&text);
                text.lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|event| event["type"] == "response.completed")
                    .unwrap_or_else(|| panic!("{text}"))["response"]
                    .take()
            }
            Self::Socket(socket) => {
                body["type"] = json!("response.create");
                socket.send(Message::text(body.to_string())).await.unwrap();
                loop {
                    let msg = socket.next().await.unwrap().unwrap();
                    search::public(msg.to_text().unwrap());
                    let mut event: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    assert_ne!(event["type"], "error", "{event}");
                    if event["type"] == "response.completed" {
                        return event["response"].take();
                    }
                }
            }
        }
    }
}

async fn compare(route: Route, socket: bool) {
    let upstream = StreamUpstream::start((0..9).map(|_| route.answer())).await;
    let (rt, addr, server) = serving(&route.config(&upstream)).await;
    let mut client = if socket {
        Client::Socket(Box::new(connect(addr).await))
    } else {
        Client::Http(crate::router(rt.clone()))
    };
    let text = json!({"role":"user","content":"describe"});
    let image = json!({"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AAEC"}]});
    let call = json!({"type":"function_call","call_id":"call_1","name":"photo","arguments":"{}"});
    let result = json!({"type":"function_call_output","call_id":"call_1","output":[{"type":"input_image","image_url":"data:image/png;base64,BAU="}]});
    let cases = [
        (vec![text.clone()], vec![image.clone()], "AAEC"),
        (vec![image.clone()], vec![text.clone()], "AAEC"),
        (vec![text], vec![call, result], "BAU="),
    ];
    for (mut first, next, data) in cases {
        let response = client.turn(&first, None).await;
        assert!(response["id"].is_string(), "{response}");
        client.turn(&next, Some(&response["id"])).await;
        // The full input uses the assistant message, not response-only item metadata.
        assert_eq!(response["output"][0]["content"][0]["text"], "ok");
        first.push(json!({"role":"assistant","content":[{"type":"output_text","text":"ok"}]}));
        first.extend(next);
        client.turn(&first, None).await;
        let sent = upstream.captured();
        let joined = &sent[sent.len() - 2].body;
        let full = &sent.last().unwrap().body;
        assert_eq!(std::str::from_utf8(joined).unwrap(), std::str::from_utf8(full).unwrap());
        assert!(std::str::from_utf8(full).unwrap().contains(data));
    }
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn codex_continues_media() {
    compare(Route::Codex, false).await;
    compare(Route::Codex, true).await;
}

#[tokio::test]
async fn gemini_continues_media() {
    compare(Route::Gemini, false).await;
    compare(Route::Gemini, true).await;
}

#[tokio::test]
async fn claude_continues_media() {
    compare(Route::Claude, false).await;
    compare(Route::Claude, true).await;
}

#[tokio::test]
async fn unjoinable_history_requests_a_full_input_retry() {
    // A signed compaction without encrypted content cannot replace the history.
    let compact = json!({"id":"cmp_1","type":"compaction","content":"sum","signature":"SIG=="});
    let upstream = StreamUpstream::start([codex_reply(compact)]).await;
    let rt = crate::testing::runtime(&Route::Codex.config(&upstream)).await;
    let router = crate::router(rt.clone());
    let first = Client::Http(router.clone())
        .turn(&[json!({"role":"user","content":"draw"})], None)
        .await;
    let next = json!({"model":"fast", "previous_response_id":first["id"],"input":"again"});
    let (status, text) = post(&router, next).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    let error = &body["error"];
    assert_eq!(error["param"], "previous_response_id");
    assert_eq!(error["code"], "previous_response_not_found");
    assert_eq!(
        error["message"],
        "The previous response cannot be continued; send the full conversation input without previous_response_id."
    );
    assert_eq!(upstream.requests(), 1);
    rt.finish_shutdown().await.unwrap();
}

fn message(text: &str) -> Value {
    json!({"type":"message","id":format!("msg_{text}"),"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]})
}

fn web_answer() -> Reply {
    codex_output(json!([
        {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"plan"}]},
        message("before"),
        {"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"news",
            "sources":[{"type":"url","url":"https://example.test"}]}},
        message("after")
    ]))
}

fn claude_search() -> Reply {
    claude_reply(&[
        json!({"type":"text","text":"before"}),
        json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"news"}}),
        json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[]}),
        json!({"type":"text","text":"after"}),
    ])
}

fn claude_reply(blocks: &[Value]) -> Reply {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"relay-model","content":[],"usage":{"input_tokens":5,"output_tokens":0}}}),
    ];
    for (index, block) in blocks.iter().enumerate() {
        events.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}));
    events.push(json!({"type":"message_stop"}));
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    Reply::sse(body)
}

async fn compare_output(route: Route, socket: bool, reply: Reply, kind: &str) {
    let mut replies = vec![reply];
    if matches!(route, Route::Chat) {
        replies.push(Reply::status(404, "application/json", "{}"));
    }
    replies.extend([route.answer(), route.answer()]);
    let upstream = StreamUpstream::start(replies).await;
    let mut config = route.config(&upstream);
    // Destinations without search items can still receive a stored search from another route.
    let source = if matches!(route, Route::Chat | Route::Gemini) {
        config.push_str(&format!("  codex:\n    - {{base-url: '{}/v1', keys: [{{api-key: fixture}}], models: [{{name: gpt-5.4, alias: search}}]}}\n", upstream.url()));
        "search"
    } else {
        "fast"
    };
    let (rt, addr, server) = serving(&config).await;
    let mut client = if socket {
        Client::Socket(Box::new(connect(addr).await))
    } else {
        Client::Http(crate::router(rt.clone()))
    };
    let mut input = vec![json!({"role":"user","content":"first"})];
    let next = [json!({"role":"user","content":"again"})];
    let response = client.send(source, &input, None).await;
    let output = response["output"].as_array().unwrap();
    assert!(
        output.iter().any(|item| item["type"] == kind
            || item["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == kind))),
        "{response}"
    );
    input.extend_from_slice(output);
    input.extend_from_slice(&next);
    client.turn(&input, None).await;
    client.turn(&next, Some(&response["id"])).await;
    let sent = upstream.captured();
    let [.., full, joined] = sent.as_slice() else {
        panic!("missing requests")
    };
    if matches!(route, Route::Chat) {
        assert_eq!(full.path, "/v1/chat/completions");
    }
    assert_eq!(joined.path, full.path);
    let full = std::str::from_utf8(&full.body).unwrap();
    let joined = std::str::from_utf8(&joined.body).unwrap();
    if matches!(route, Route::Claude) {
        assert!(!full.contains("server_tool_use"));
        assert!(joined.contains("server_tool_use") && joined.contains("web_search_tool_result"));
    } else {
        assert_eq!(joined, full);
    }
    if matches!(route, Route::Codex) {
        assert!(full.contains(kind), "{full}");
    }
    if kind == "web_search_call" {
        assert!(full.contains("before") && full.contains("after"), "{full}");
    }
    if kind == "image_generation_call" {
        assert!(full.contains("AQID"), "{full}");
    }
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn codex_continues_search() {
    compare_output(Route::Codex, false, web_answer(), "web_search_call").await;
}

#[tokio::test]
async fn claude_continues_search() {
    compare_output(Route::Claude, false, claude_search(), "web_search_call").await;
}

/// Without a result we cannot replay the search. The thinking after it goes with it;
/// the thinking before it and that of other answers stays.
#[tokio::test]
async fn claude_continues_search_between_thinking() {
    let thinking = |n: u8| json!({"type":"thinking","thinking":format!("plan {n}"),"signature":format!("sig-{n}")});
    let text = |text: &str| json!({"type":"text","text":text});
    let upstream = StreamUpstream::start([
        claude_reply(&[
            thinking(1),
            json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"news"}}),
            thinking(2),
            json!({"type":"redacted_thinking","data":"hidden"}),
            text("found"),
        ]),
        claude_reply(&[thinking(3), text("again")]),
        Route::Claude.answer(),
    ])
    .await;
    let (rt, _, server) = serving(&Route::Claude.config(&upstream)).await;
    let mut client = Client::Http(crate::router(rt.clone()));
    let user = |text: &str| [json!({"role":"user","content":text})];
    let first = client.turn(&user("first"), None).await;
    let second = client.turn(&user("second"), Some(&first["id"])).await;
    client.turn(&user("third"), Some(&second["id"])).await;
    let sent: Value = serde_json::from_slice(&upstream.captured()[2].body).unwrap();
    let blocks: Vec<_> = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .flat_map(|message| message["content"].as_array().unwrap())
        .map(|block| block.get("signature").or(block.get("text")).unwrap_or(block).clone())
        .collect();
    assert_eq!(blocks, ["sig-1", "found", "sig-3", "again"], "{sent}");
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn gemini_continues_search() {
    compare_output(Route::Gemini, false, web_answer(), "web_search_call").await;
}

#[tokio::test]
async fn chat_continues_search() {
    compare_output(Route::Chat, false, web_answer(), "web_search_call").await;
}

#[tokio::test]
async fn codex_continues_generated_image() {
    for socket in [false, true] {
        let reply = codex_output(json!([
            {"type":"image_generation_call","id":"img_1","status":"completed","result":"AQID","output_format":"png"},
            message("picture")
        ]));
        compare_output(Route::Codex, socket, reply, "image_generation_call").await;
    }
}

#[tokio::test]
async fn codex_continues_refusal() {
    let mut item = message("before");
    item["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"refusal","refusal":"no"}));
    compare_output(Route::Codex, false, codex_reply(item), "refusal").await;
}

#[tokio::test]
async fn codex_continues_hosted_items() {
    let reply = codex_output(json!([
        {"id":"ci","type":"code_interpreter_call","status":"completed","container_id":"c","code":"print(1)","outputs":[{"type":"logs","logs":"1"}]},
        {"id":"fs","type":"file_search_call","status":"completed","queries":["q"],"results":[{"file_id":"f","text":"hit","score":0.7}]},
        {"id":"mc","type":"mcp_call","name":"lookup","arguments":"{}","server_label":"remote","status":"failed","output":null,"error":{"message":"denied"}},
        {"id":"cu","type":"computer_call","status":"completed","call_id":"call_1","action":{"type":"screenshot"}},
        {"id":"sh","type":"shell_call","status":"completed","call_id":"call_2","action":{"commands":["pwd"]}},
        message("done")
    ]));
    compare_output(Route::Codex, false, reply, "code_interpreter_call").await;
}

#[path = "continue_search.rs"]
mod search;
