use super::claude_parameters::Client;
use super::serving;
use super::stream_upstream::{Reply, StreamUpstream};
use serde_json::{Value, json};

const MODEL: &str = "gemini-2.5-pro";
const NEW: &str = "gemini-3-flash";
const URL: &str = "https://example.invalid/weather";
const TEXT: &str = "☀ Sunny";

fn options(client: Client) -> Value {
    match client {
        Client::Chat => json!({"web_search_options":{"search_context_size":"low"}}),
        Client::Responses => json!({"tools":[{"type":"web_search"}]}),
        Client::Claude => json!({"tools":[{"type":"web_search_20250305","name":"web_search"}]}),
        Client::Gemini => unreachable!(),
    }
}

fn answer(text: &str) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7}})
}

fn grounded(stream: bool) -> Reply {
    let mut body = answer(if stream { "Sunny" } else { TEXT });
    body["candidates"][0]["groundingMetadata"] = json!({
        "webSearchQueries":["forecast","today"],
        "groundingChunks":[{"web":{"title":"Weather","uri":URL}}],
        "groundingSupports":[{"segment":{"startIndex":4,"endIndex":9,"text":"Sunny"},"groundingChunkIndices":[0]}]
    });
    if stream {
        body["candidates"][0]["content"]["parts"][0]["thoughtSignature"] = json!("signature");
        let first = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"☀ "}]}}]});
        Reply::sse(format!("data: {first}\n\ndata: {body}\n\n"))
    } else {
        Reply::json(body.to_string())
    }
}

fn config(upstream: &StreamUpstream) -> String {
    format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  gemini:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}], models: [{{name: {MODEL}}}, {{name: {NEW}}}]}}\n",
        upstream.url()
    )
}

fn citation(page: &Value) {
    assert_eq!(page["url"], URL, "{page}");
    assert_eq!(page["title"], "Weather");
    assert_eq!(page["start_index"], 2);
    assert_eq!(page["end_index"], 7);
}

fn check_answer(client: Client, stream: bool, body: &str) -> Value {
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let result: Value = if stream {
        Value::Null
    } else {
        serde_json::from_str(body).unwrap()
    };
    match client {
        Client::Responses => {
            let response = if stream {
                assert!(
                    events.iter().any(|v| v["type"] == "response.web_search_call.completed"),
                    "{body}"
                );
                let added = events
                    .iter()
                    .find(|v| v["type"] == "response.output_text.annotation.added")
                    .unwrap();
                citation(&added["annotation"]);
                &events.last().unwrap()["response"]
            } else {
                &result
            };
            let items = response["output"].as_array().unwrap();
            let call = items.iter().find(|v| v["type"] == "web_search_call").unwrap();
            assert_eq!(call["status"], "completed");
            assert_eq!(call["action"]["queries"], json!(["forecast", "today"]));
            let message = items.iter().find(|v| v["type"] == "message").unwrap();
            citation(&message["content"][0]["annotations"][0]);
            json!(items)
        }
        Client::Chat => {
            let field = if stream { "delta" } else { "message" };
            let reply = if stream {
                events
                    .iter()
                    .find(|v| v["choices"][0][field]["annotations"].is_array())
                    .unwrap()
            } else {
                &result
            };
            let message = &reply["choices"][0][field];
            citation(&message["annotations"][0]["url_citation"]);
            json!(message)
        }
        Client::Claude => messages_answer(stream, body, &events, &result),
        Client::Gemini => unreachable!(),
    }
}

fn messages_answer(stream: bool, body: &str, events: &[Value], result: &Value) -> Value {
    let blocks = if stream {
        events.iter().filter_map(|v| v.get("content_block").cloned()).collect()
    } else {
        result["content"].as_array().unwrap().clone()
    };
    let block = |kind| blocks.iter().find(|v| v["type"] == kind).unwrap();
    let call = block("server_tool_use");
    assert_eq!(call["name"], "web_search");
    let result = block("web_search_tool_result");
    assert_eq!(call["id"], result["tool_use_id"]);
    assert_eq!(result["content"][0]["url"], URL);
    let page = if stream {
        assert!(
            events
                .iter()
                .any(|v| v["delta"]["partial_json"] == r#"{"query":"forecast"}"#)
        );
        let citation = events
            .iter()
            .position(|v| v["delta"]["type"] == "citations_delta")
            .unwrap();
        let stop = events.iter().position(|v| v["type"] == "content_block_stop").unwrap();
        assert!(citation < stop, "{body}");
        &events[citation]["delta"]["citation"]
    } else {
        assert_eq!(call["input"]["query"], "forecast");
        &block("text")["citations"][0]
    };
    assert_eq!(page["url"], URL);
    assert_eq!(page["cited_text"], "Sunny");
    json!(blocks)
}

#[tokio::test]
async fn gemini_search_clients_and_replay() {
    for client in [Client::Responses, Client::Chat, Client::Claude] {
        for stream in [false, true] {
            let upstream = StreamUpstream::start([grounded(stream), Reply::json(answer("ok").to_string())]).await;
            let (_, addr, server) = serving(&config(&upstream)).await;
            let mut request = options(client);
            let (status, body) = client.post(addr, MODEL, stream, &request).await;
            assert_eq!(status, 200, "{client:?} {body}");
            let sent: Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
            assert_eq!(sent["tools"], json!([{"googleSearch":{}}]), "{sent}");
            let history = check_answer(client, stream, &body);
            if !stream {
                if client == Client::Responses {
                    let mut items = history.as_array().unwrap().clone();
                    items.insert(0, json!({"role":"user","content":"hi"}));
                    items.push(json!({"role":"user","content":"next"}));
                    request["input"] = json!(items);
                } else {
                    let message = if client == Client::Chat {
                        history
                    } else {
                        json!({"role":"assistant","content":history})
                    };
                    request["messages"] =
                        json!([{"role":"user","content":"hi"},message,{"role":"user","content":"next"}]);
                }
                let (status, body) = client.post(addr, MODEL, false, &request).await;
                assert_eq!(status, 200, "{client:?} replay: {body}");
                assert!(
                    !body.contains("web_search_call")
                        && !body.contains("server_tool_use")
                        && !body.contains("url_citation"),
                    "{body}"
                );
                let sent: Value = serde_json::from_slice(&upstream.captured()[1].body).unwrap();
                assert_eq!(sent["contents"][1]["parts"], json!([{"text":TEXT}]), "{sent}");
            }
            server.abort();
        }
    }
}

#[tokio::test]
async fn gemini_search_combinations_and_choices() {
    let search = json!({"type":"web_search"});
    let function = json!({"type":"function","name":"lookup","parameters":{"type":"object"}});
    let both = json!([search, function]);
    for (model, tools, choice, functions, web) in [
        (MODEL, both.clone(), json!("auto"), true, false),
        (NEW, both.clone(), json!("auto"), true, false),
        (NEW, json!([search]), json!("auto"), false, true),
        (NEW, both, json!({"type":"function","name":"lookup"}), true, false),
        (MODEL, json!([search]), json!("none"), false, false),
    ] {
        let upstream = StreamUpstream::start([Reply::json(answer("ok").to_string())]).await;
        let (_, addr, server) = serving(&config(&upstream)).await;
        let extra = json!({"tools":tools,"tool_choice":choice});
        let (status, body) = Client::Responses.post(addr, model, false, &extra).await;
        assert_eq!(status, 200, "{body}");
        let sent: Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
        assert_eq!(
            sent["tools"][0]["functionDeclarations"][0]["name"] == "lookup",
            functions,
            "{sent}"
        );
        assert_eq!(sent.to_string().contains("googleSearch"), web, "{sent}");
        assert!(!sent.to_string().contains("includeServerSideToolInvocations"), "{sent}");
        server.abort();
    }
}
