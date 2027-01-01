use super::*;

const GPT: &str = "copilot/gpt-5.3-codex";
const CLAUDE: &str = "copilot/claude-sonnet-5";
const RESPONSES: &str = "/responses";
const MESSAGES: &str = "/v1/messages";

fn responses(stream: bool) -> Reply {
    let message = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"hello","annotations":[]}]});
    let body = json!({"id":"resp_1","object":"response","model":"gpt-5.3-codex","created_at":1,
        "status":"completed","output":[message],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}});
    if stream {
        let end = json!({"type":"response.completed","response":body});
        events(format!("event: response.completed\ndata: {end}\n\n"))
    } else {
        json_reply(200, body)
    }
}

fn messages(stream: bool) -> Reply {
    let mut body = json!({"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5",
        "content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}});
    if !stream {
        body["content"] = json!([{"type":"text","text":"hello"}]);
        body["stop_reason"] = json!("end_turn");
        body["usage"]["output_tokens"] = json!(2);
        return json_reply(200, body);
    }
    let frames = [
        json!({"type":"message_start","message":body}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    events(
        frames
            .iter()
            .map(|f| format!("event: {}\ndata: {f}\n\n", f["type"].as_str().unwrap()))
            .collect(),
    )
}

pub(super) fn reply(path: &str, body: &Value) -> Reply {
    let stream = body["stream"] == true;
    match path {
        RESPONSES => responses(stream),
        MESSAGES => messages(stream),
        "/chat/completions" => answer(body),
        _ => panic!("unexpected endpoint {path}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_client_reaches_responses_and_messages_streamed_and_not() {
    let server = Server::new(HOST, |path, _, body| reply(path, body)).await;
    for (model, upstream) in [(GPT, RESPONSES), (CLAUDE, MESSAGES)] {
        for stream in [false, true] {
            for (path, body) in requests(model, stream) {
                let (status, text) = server.post(&path, body).await;
                assert_eq!(status, StatusCode::OK, "{model} {path}: {text}");
                assert!(text.contains("hello"), "{model} {path}: {text}");
                let seen = server.seen.lock().unwrap();
                let sent = seen.last().unwrap();
                assert_eq!(sent.path, upstream);
                assert_eq!(sent.headers["authorization"], "Bearer fake-token");
                assert_eq!(sent.headers["x-initiator"], "user");
                assert_eq!(sent.body["model"], model.strip_prefix("copilot/").unwrap());
                assert!(sent.body["stream_options"].is_null());
                if !path.starts_with("/v1beta/") {
                    assert_eq!(sent.body["stream"] == true, stream);
                }
                if upstream == RESPONSES {
                    assert!(sent.body["input"].is_array());
                    assert_eq!(sent.body["store"], false);
                } else {
                    assert_eq!(sent.headers["anthropic-version"], "2023-06-01");
                    assert!(sent.body["messages"].is_array());
                    assert!(sent.body["max_tokens"].is_number());
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_issuing_protocol_gets_its_opaque_history() {
    let server = Server::new(HOST, |path, _, body| reply(path, body)).await;
    for model in [GPT, CLAUDE, MODEL] {
        let encrypted = json!({"model":model,"input":[
            {"type":"message","role":"user","content":"first"},
            {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-reasoning"},
            {"type":"message","role":"assistant","content":"prior"},
            {"type":"message","role":"user","content":"again"}]});
        let signed = json!({"model":model,"max_tokens":4096,"messages":[
            {"role":"user","content":"first"},
            {"role":"assistant","content":[{"type":"thinking","thinking":"thought","signature":"opaque-signature"},
                {"type":"text","text":"prior"}]},
            {"role":"user","content":"again"}]});
        for (path, body, value, keep) in [
            ("/v1/responses", encrypted, "opaque-reasoning", model == GPT),
            (MESSAGES, signed, "opaque-signature", model == CLAUDE),
        ] {
            let (status, text) = server.post(path, body).await;
            assert_eq!(status, StatusCode::OK, "{path} {model}: {text}");
            let wire = server.seen.lock().unwrap().last().unwrap().body.to_string();
            assert_eq!(wire.contains(value), keep, "{path} {model}: {wire}");
            assert!(wire.contains("prior"));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_turn_is_resent_without_a_native_reference() {
    let server = Server::new(HOST, |path, _, body| reply(path, body)).await;
    let first = json!({"model":GPT,"input":"first","store":true});
    let (status, text) = server.post("/v1/responses", first).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    let next = json!({"model":GPT,"input":"second","previous_response_id":answer["id"]});
    let (status, text) = server.post("/v1/responses", next).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let seen = server.seen.lock().unwrap();
    let body = &seen[1].body;
    assert!(body.get("previous_response_id").is_none());
    for word in ["first", "hello", "second"] {
        assert!(body["input"].to_string().contains(word), "{body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_endpoints_snap_effort() {
    let server = Server::new(HOST, |path, _, body| reply(path, body)).await;
    for (model, path, field) in [
        (GPT, "/v1/responses", "/reasoning/effort"),
        (CLAUDE, MESSAGES, "/output_config/effort"),
    ] {
        let mut body = requests(model, false).into_iter().find(|r| r.0 == path).unwrap().1;
        if model == GPT {
            body["reasoning"] = json!({"effort":"minimal"});
        } else {
            body["thinking"] = json!({"type":"adaptive"});
            body["output_config"] = json!({"effort":"minimal"});
        }
        let (status, text) = server.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let seen = server.seen.lock().unwrap();
        let sent = &seen.last().unwrap().body;
        assert_eq!(sent.pointer(field), Some(&json!("low")), "{sent}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_translated_levels_use_the_models_default() {
    let server = Server::new(HOST, |path, _, body| reply(path, body)).await;
    for model in [GPT, CLAUDE] {
        let mut body = chat("hi");
        body["model"] = json!(model);
        body["reasoning_effort"] = json!("ultra");
        let (status, text) = server.post(CHAT, body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let seen = server.seen.lock().unwrap();
        let sent = &seen.last().unwrap().body;
        assert!(!sent.to_string().contains("ultra"), "{sent}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_claude_copilot_responses_carries_matching_reasoning() {
    let signatures: Value = serde_json::from_str(include_str!(
        "../../../../ck-translate/tests/fixtures/reasoning-signatures.json"
    ))
    .unwrap();
    let server = Server::new(HOST, |path, _, body| reply(path, body)).await;
    for model in [GPT, CLAUDE, MODEL] {
        let history = json!({"model":model,"max_tokens":4096,"messages":[
            {"role":"user","content":"question"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"first thought","signature":signatures["gpt"]},
                {"type":"thinking","thinking":"second thought","signature":signatures["grok"]},
                {"type":"text","text":"answer"}
            ]},
            {"role":"user","content":"next"}
        ]});
        let (status, text) = server.post(MESSAGES, history).await;
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
        let seen = server.seen.lock().unwrap();
        let sent = seen.last().unwrap();
        if model == GPT {
            assert_eq!(
                sent.body["input"][1],
                json!({"type":"reasoning","summary":[],"encrypted_content":signatures["gpt"]})
            );
            assert_eq!(sent.body["input"][2]["role"], "assistant");
            assert_eq!(sent.body["include"], json!(["reasoning.encrypted_content"]));
            assert_eq!(sent.body["store"], false);
        }
        // The native Messages route already forwards both signatures unchanged.
        let body = sent.body.to_string();
        assert_eq!(body.contains(signatures["gpt"].as_str().unwrap()), model != MODEL);
        assert_eq!(body.contains(signatures["grok"].as_str().unwrap()), model == CLAUDE);
    }
}
