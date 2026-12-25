//! A Responses client's own tools come back from the browser's answer as it declared them.
use super::*;

#[tokio::test]
async fn a_responses_client_gets_its_own_tools_back() {
    let body = json!({"model": "gemini-2.5-flash", "input": "hi", "tools": [
        {"type": "namespace", "name": "n", "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]},
        {"type": "custom", "name": "notes"}
    ]});
    let part = |name: &str, args: Value| json!({"functionCall": {"name": name, "args": args}});
    let answer = json!({
        "candidates": [{"index": 0, "finishReason": "STOP", "content": {"role": "model", "parts": [
            part("n__f", json!({"x": 1})),
            part("notes", json!({"input": "one"}))
        ]}}],
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}
    })
    .to_string();
    for op in ["execute", "stream"] {
        let mut body = body.clone();
        body["stream"] = json!(op == "stream");
        let scenario = json!({"name": op, "op": op, "source": "openai-response", "model": "gemini-2.5-flash",
                              "payload": body.to_string()});
        let relay = Arc::new(Relay::default());
        let (session, mut frames) = relay.connect_as(CHANNEL.into());
        let executors = executors(&relay);
        let (streams, exchange) = (Streams::new(), exchange(&scenario));
        let browser = async {
            let frame: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
            let send = async |kind: &str, payload: Value| {
                let message = json!({"id": frame["id"], "type": kind, "payload": payload});
                session.receive(message.to_string().as_bytes()).await.unwrap();
            };
            if op == "stream" {
                send("stream_chunk", json!({"data": answer})).await;
                send("stream_end", json!({})).await;
            } else {
                send("http_response", json!({"status": 200, "body": answer})).await;
            }
        };
        let ((), outcome) = tokio::join!(browser, attempt(&executors, &streams, &scenario, &exchange));
        assert!(outcome.error.is_none(), "{op}: {:?}", outcome.error);
        let out = String::from_utf8(outcome.client).unwrap();
        assert!(out.contains(r#""namespace":"n""#), "{op}: {out}");
        assert!(out.contains(r#""type":"custom_tool_call""#), "{op}: {out}");
        assert!(out.contains(r#""input":"one""#), "{op}: {out}");
        assert!(!out.contains("n__f"), "{op}: {out}");
    }
}
