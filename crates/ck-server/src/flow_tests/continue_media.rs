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
}

impl Route {
    fn config(self, upstream: &StreamUpstream) -> String {
        let (provider, model, suffix) = match self {
            Self::Codex => ("codex", "gpt-5.4", "/v1"),
            Self::Gemini => ("gemini", "gemini-2.5-pro", ""),
            Self::Claude => ("claude", "relay-model", ""),
        };
        format!(
            "access: {{api-keys: [demo-key]}}\nresponses: {{native-continuation-exclude: ['*']}}\napi-keys:\n  {provider}:\n    - {{base-url: '{}{suffix}', keys: [{{api-key: fixture}}], models: [{{name: {model}, alias: fast}}]}}\n",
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
    let mut response =
        json!({"id":"resp_1","object":"response","created_at":1,"model":"gpt-5.4","status":"in_progress","output":[]});
    let start = json!({"type":"response.created","response":response});
    response["status"] = json!("completed");
    response["output"] = json!([item]);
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
        let mut body =
            json!({"model":"fast", "input":input, "prompt_cache_key":"continue-test", "store":true, "stream":true});
        if let Some(id) = previous {
            body["previous_response_id"] = id.clone();
        }
        match self {
            Self::Http(router) => {
                let (status, text) = post(router, body).await;
                assert_eq!(status, StatusCode::OK, "{text}");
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
    // Generated images are response records, not registered input parts.
    let image =
        json!({"type":"image_generation_call","id":"img_1","status":"completed","result":"AQID","output_format":"png"});
    let upstream = StreamUpstream::start([codex_reply(image)]).await;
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
