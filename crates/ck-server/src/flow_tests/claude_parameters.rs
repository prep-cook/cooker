use std::net::SocketAddr;

use serde_json::{Value, json};

use super::stream_upstream::{Reply, StreamUpstream};
use super::{Duration, serving};

const OLD: &str = "claude-haiku-4-5-20251001";
const HYBRID: &str = "claude-sonnet-4-6";
const OPUS: &str = "claude-opus-4-5-20251101";
const NEW: &str = "claude-haiku-5-5";
const UNKNOWN: &str = "claude-custom-5-5";
const MESSAGE: &str = r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":"Hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#;
const SSE: &str = concat!(
    "event: message_start\ndata: ",
    r#"{"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[],"usage":{"input_tokens":3,"output_tokens":0}}}"#,
    "\n\nevent: content_block_start\ndata: ",
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Hello"}}"#,
    "\n\nevent: content_block_stop\ndata: ",
    r#"{"type":"content_block_stop","index":0}"#,
    "\n\nevent: message_delta\ndata: ",
    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
    "\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Client {
    Chat,
    Responses,
    Gemini,
    Claude,
}

impl Client {
    fn body(self, model: &str, stream: bool, extra: &Value) -> Value {
        let mut body = match self {
            Self::Chat => json!({"model":model,"stream":stream,"max_completion_tokens":4096,
                "messages":[{"role":"user","content":"hi"}]}),
            Self::Responses => {
                json!({"model":model,"stream":stream,"max_output_tokens":4096,"input":"hi","store":false})
            }
            Self::Gemini => json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
                "generationConfig":{"maxOutputTokens":4096}}),
            Self::Claude => json!({"model":model,"stream":stream,"max_tokens":4096,
                "messages":[{"role":"user","content":"hi"}]}),
        };
        let target = if self == Self::Gemini {
            &mut body["generationConfig"]
        } else {
            &mut body
        };
        target
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    }

    pub(super) async fn post(self, addr: SocketAddr, model: &str, stream: bool, extra: &Value) -> (u16, String) {
        self.post_body(addr, model, stream, &self.body(model, stream, extra))
            .await
    }

    async fn post_body(self, addr: SocketAddr, model: &str, stream: bool, body: &Value) -> (u16, String) {
        let path = match self {
            Self::Chat => "/v1/chat/completions".into(),
            Self::Responses => "/v1/responses".into(),
            Self::Gemini if stream => format!("/v1beta/models/{model}:streamGenerateContent?alt=sse"),
            Self::Gemini => format!("/v1beta/models/{model}:generateContent"),
            Self::Claude => "/v1/messages".into(),
        };
        let result = wreq::Client::new()
            .post(format!("http://{addr}{path}"))
            .bearer_auth("demo-key")
            .json(body)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .unwrap();
        (result.status().as_u16(), result.text().await.unwrap())
    }
}

async fn gateway(upstream: &StreamUpstream) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (_, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  claude:\n    - {{base-url: '{}', keys: [{{api-key: sk-fixture}}], models: [{{name: {OLD}}}, {{name: {NEW}}}, {{name: {UNKNOWN}}}, {{name: {HYBRID}}}, {{name: {OPUS}}}]}}\n",
        upstream.url()
    )).await;
    (addr, server)
}

fn send_cases() -> [(Client, Value); 4] {
    [
        (
            Client::Chat,
            json!({"temperature":0.6,"top_p":0.95,"n":1,"seed":42,"presence_penalty":0,
            "frequency_penalty":0,"logit_bias":{"123":0},"logprobs":false,"top_logprobs":2,
            "modalities":["text"],"reasoning_effort":"low"}),
        ),
        (
            Client::Responses,
            json!({"temperature":0.6,"top_p":0.95,"top_logprobs":2,"reasoning":{"budget_tokens":1024}}),
        ),
        (
            Client::Gemini,
            json!({"temperature":0.6,"topP":0.95,"topK":10,"candidateCount":1,"seed":42,
            "presencePenalty":0.3,"frequencyPenalty":0.2,"responseLogprobs":false,"logprobs":2,
            "thinkingConfig":{"thinkingBudget":1024}}),
        ),
        (
            Client::Claude,
            json!({"temperature":0.6,"top_p":0.95,"top_k":10,
            "thinking":{"type":"enabled","budget_tokens":1024}}),
        ),
    ]
}

#[tokio::test]
async fn claude_parameters_translate_stream_and_whole_requests() {
    for model in [OLD, NEW] {
        for (client, extra) in send_cases() {
            let upstream = StreamUpstream::start([
                if client == Client::Claude {
                    Reply::json(MESSAGE)
                } else {
                    Reply::sse(SSE)
                },
                Reply::sse(SSE),
            ])
            .await;
            let (addr, server) = gateway(&upstream).await;
            for stream in [false, true] {
                let (status, answer) = client.post(addr, model, stream, &extra).await;
                assert_eq!(status, 200, "{model}, {client:?}, {stream}: {answer}");
                assert!(answer.contains("Hello"), "{answer}");
                let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
                assert_eq!(sent["stream"], stream || client != Client::Claude);
                assert_eq!(sent["model"], model);
                let recent = model == NEW;
                assert_eq!(sent["top_p"], if recent { Value::Null } else { json!(0.95) }, "{sent}");
                for key in [
                    "temperature",
                    "top_k",
                    "n",
                    "seed",
                    "presence_penalty",
                    "frequency_penalty",
                    "logit_bias",
                    "logprobs",
                    "top_logprobs",
                    "modalities",
                    "generationConfig",
                    "candidateCount",
                    "topK",
                ] {
                    assert!(sent.get(key).is_none(), "unexpected {key}: {sent}");
                }
                if recent {
                    assert_eq!(sent["thinking"], json!({"type":"adaptive"}), "{sent}");
                    assert_eq!(sent["output_config"]["effort"], "low", "{sent}");
                } else {
                    assert_eq!(
                        sent["thinking"],
                        json!({"type":"enabled","budget_tokens":1024}),
                        "{client:?}: {sent}"
                    );
                    assert!(sent["output_config"].get("effort").is_none(), "{sent}");
                }
            }
            server.abort();
        }
    }
}

fn refusal_cases() -> [(Client, Value, &'static str); 14] {
    [
        (Client::Chat, json!({"n":2}), "n"),
        (Client::Chat, json!({"logprobs":true,"top_logprobs":2}), "logprobs"),
        (Client::Chat, json!({"modalities":["text","audio"]}), "modalities"),
        (Client::Chat, json!({"audio":{"voice":"alloy","format":"wav"}}), "audio"),
        (
            Client::Chat,
            json!({"prediction":{"type":"content","content":"hi"}}),
            "prediction",
        ),
        (
            Client::Chat,
            json!({"response_format":{"type":"json_object"}}),
            "response_format",
        ),
        (
            Client::Responses,
            json!({"text":{"format":{"type":"json_object"}}}),
            "text.format",
        ),
        (
            Client::Responses,
            json!({"include":["message.output_text.logprobs"],"top_logprobs":2}),
            "include",
        ),
        (Client::Gemini, json!({"candidateCount":2}), "candidateCount"),
        (
            Client::Gemini,
            json!({"responseLogprobs":true,"logprobs":2}),
            "responseLogprobs",
        ),
        (
            Client::Gemini,
            json!({"responseModalities":["AUDIO"]}),
            "responseModalities",
        ),
        (
            Client::Gemini,
            json!({"speechConfig":{"voiceConfig":{}}}),
            "speechConfig",
        ),
        (
            Client::Gemini,
            json!({"responseMimeType":"application/json"}),
            "responseMimeType",
        ),
        (
            Client::Claude,
            json!({"output_config":{"format":{"type":"json_object"}}}),
            "output_config.format",
        ),
    ]
}

#[tokio::test]
async fn claude_parameters_refuse_output_controls_before_sending() {
    let upstream = StreamUpstream::start([]).await;
    let (addr, server) = gateway(&upstream).await;
    let rows = refusal_cases();
    for model in [OLD, NEW] {
        for stream in [false, true] {
            for (client, extra, param) in &rows {
                let (status, body) = client.post(addr, model, stream, extra).await;
                assert_eq!(status, 400, "{client:?}, {param}: {body}");
                let body: Value = serde_json::from_str(&body).unwrap();
                let error = &body["error"];
                assert_eq!(
                    error["message"],
                    format!("{param} is not supported by this model's API"),
                    "{body}"
                );
                if *client == Client::Gemini {
                    assert_eq!(error["status"], "INVALID_ARGUMENT", "{body}");
                    assert_eq!(error["code"], 400);
                } else {
                    assert_eq!(error["type"], "invalid_request_error", "{body}");
                    if *client != Client::Claude {
                        assert_eq!(error["param"], *param, "{body}");
                    } else {
                        assert_eq!(body["type"], "error");
                    }
                }
            }
        }
    }
    assert_eq!(upstream.requests(), 0);
    server.abort();
}

#[tokio::test]
async fn claude_parameters_handle_native_effort_and_unknown_sampling() {
    let upstream = StreamUpstream::start([Reply::json(MESSAGE), Reply::json(MESSAGE), Reply::json(MESSAGE)]).await;
    let (addr, server) = gateway(&upstream).await;
    let rows = [
        (OLD, json!({"top_p":0.95,"thinking":{"type":"adaptive"}}), 4095),
        (OLD, json!({"output_config":{"effort":"low"}}), 1024),
        (UNKNOWN, json!({"temperature":0.6,"top_p":0.95,"top_k":10}), 0),
    ];
    for (model, extra, budget) in rows {
        let (status, answer) = Client::Claude.post(addr, model, false, &extra).await;
        assert_eq!(status, 200, "{model}: {answer}");
        let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
        if budget > 0 {
            assert_eq!(
                sent["thinking"],
                json!({"type":"enabled","budget_tokens":budget}),
                "{sent}"
            );
            assert!(sent["output_config"].get("effort").is_none(), "{sent}");
        }
        for key in ["temperature", "top_p", "top_k"] {
            assert_eq!(sent[key], extra[key], "{model}: {sent}");
        }
    }
    server.abort();
}

#[tokio::test]
async fn claude_parameters_sampling_tracks_encoded_thinking() {
    // Doubles as a check that missing or disabled thinking does not drop sampling.
    let rows = [
        (false, 0.6, 0.95, Some(0.6), None),
        (true, 0.6, 0.94, None, None),
        (true, 0.6, 0.95, None, Some(0.95)),
        (true, 0.6, 1.0, None, Some(1.0)),
        (true, 1.0, 0.99, Some(1.0), None),
    ];
    let upstream = StreamUpstream::start((0..rows.len() * 4).map(|_| Reply::sse(SSE))).await;
    let (addr, server) = gateway(&upstream).await;
    for model in [OLD, HYBRID] {
        for client in [Client::Chat, Client::Gemini] {
            for (thinking, temperature, top_p, want_temperature, want_top_p) in rows {
                let extra = if client == Client::Chat {
                    json!({"temperature":temperature,"top_p":top_p,
                        "reasoning_effort":if thinking { "low" } else { "none" }})
                } else {
                    json!({"temperature":temperature,"topP":top_p,"topK":10,
                        "thinkingConfig":{"thinkingBudget":if thinking { 1024 } else { 0 }}})
                };
                let (status, answer) = client.post(addr, model, false, &extra).await;
                assert_eq!(status, 200, "{model}, {client:?}: {answer}");
                let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
                let kind = match (thinking, model) {
                    (false, _) => "disabled",
                    (true, OLD) => "enabled",
                    (true, _) => "adaptive",
                };
                assert_eq!(sent["thinking"]["type"], kind, "{model}, {client:?}: {sent}");
                assert_eq!(
                    sent.get("temperature").cloned(),
                    want_temperature.map(|n| json!(n)),
                    "{sent}"
                );
                assert_eq!(sent.get("top_p").cloned(), want_top_p.map(|n| json!(n)), "{sent}");
                assert_eq!(
                    sent.get("top_k").and_then(Value::as_u64),
                    (!thinking && client == Client::Gemini).then_some(10),
                    "{sent}"
                );
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn claude_parameters_accept_null_chat_sampling() {
    let upstream = StreamUpstream::start((0..4).map(|_| Reply::sse(SSE))).await;
    let (addr, server) = gateway(&upstream).await;
    for (model, top_p) in [
        (OLD, json!(0.8)),
        (OLD, Value::Null),
        (NEW, Value::Null),
        (UNKNOWN, Value::Null),
    ] {
        let (status, answer) = Client::Chat
            .post(addr, model, false, &json!({"temperature":null,"top_p":top_p}))
            .await;
        assert_eq!(status, 200, "{model}: {answer}");
        let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
        assert!(sent.get("temperature").is_none(), "{sent}");
        assert_eq!(sent.get("top_p"), (!top_p.is_null()).then_some(&top_p), "{sent}");
    }
    server.abort();
}

#[tokio::test]
async fn claude_parameters_preserve_opus_effort_with_or_without_a_budget() {
    let upstream = StreamUpstream::start((0..2).map(|_| Reply::json(MESSAGE))).await;
    let (addr, server) = gateway(&upstream).await;
    for budget in [None, Some(json!({"type":"enabled","budget_tokens":2048}))] {
        let mut extra = json!({"output_config":{"effort":"medium"}});
        if let Some(thinking) = &budget {
            extra["thinking"] = thinking.clone();
        }
        let (status, answer) = Client::Claude.post(addr, OPUS, false, &extra).await;
        assert_eq!(status, 200, "{answer}");
        let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
        assert_eq!(sent.get("thinking"), budget.as_ref(), "{sent}");
        assert_eq!(sent["output_config"], extra["output_config"], "{sent}");
    }
    server.abort();
}

#[tokio::test]
async fn claude_parameters_keep_confirmed_client_bytes() {
    let upstream = StreamUpstream::start([Reply::json(MESSAGE)]).await;
    let (addr, server) = gateway(&upstream).await;
    let user = json!({"device_id":"b".repeat(64),"session_id":"0c9a7f3e-1b2d-4e5f-8a6b-7c8d9e0f1a2b"});
    let body = format!(
        "{{ \"model\": \"{NEW}\", \"max_tokens\": 4096, \"stream\": false, \"temperature\": 1.0,\n \"metadata\":{{\"user_id\":{}}}, \"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}] }}",
        json!(user.to_string())
    );
    let response = wreq::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .bearer_auth("demo-key")
        .header("content-type", "application/json")
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .header("anthropic-beta", "claude-code-20250219")
        .header("x-stainless-package-version", "0.112.1")
        .header("x-stainless-runtime-version", "v26.3.0")
        .body(body.clone())
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(upstream.captured()[0].body, body.as_bytes());
    server.abort();
}

#[tokio::test]
async fn claude_parameters_skip_claude_and_send_n_to_openai() {
    let claude = StreamUpstream::start([Reply::sse(SSE)]).await;
    let reply = json!({"id":"chatcmpl-fixture","object":"chat.completion","model":"chat-upstream","choices":[
        {"index":0,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"},
        {"index":1,"message":{"role":"assistant","content":"second"},"finish_reason":"stop"}
    ],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}});
    let openai = StreamUpstream::start([Reply::json(reply.to_string())]).await;
    let (_, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}
api-keys:
  claude:
    - {{name: mock-claude, base-url: '{}', keys: [{{api-key: sk-fixture}}], models: [{{name: {OLD}, alias: shared}}]}}
  openai-compatibility:
    - {{name: mock-openai, base-url: '{}/v1', keys: [{{api-key: sk-fixture}}], models: [{{name: chat-upstream, alias: shared}}]}}
routing:
  providers:
    order: [mock-claude, mock-openai]
",
        claude.url(), openai.url()
    )).await;
    let (status, answer) = Client::Chat.post(addr, "shared", false, &json!({"n":1})).await;
    assert_eq!(status, 200, "{answer}");
    assert!(answer.contains("Hello"), "{answer}");
    assert_eq!(claude.requests(), 1);
    assert_eq!(openai.requests(), 0);

    let (status, answer) = Client::Chat.post(addr, "shared", false, &json!({"n":2})).await;
    assert_eq!(status, 200, "{answer}");
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "first", "{answer}");
    assert_eq!(answer["choices"][1]["message"]["content"], "second", "{answer}");
    assert_eq!(claude.requests(), 1);
    assert_eq!(openai.requests(), 1);
    let sent: Value = serde_json::from_slice(&openai.captured()[0].body).unwrap();
    assert_eq!(sent["n"], 2, "{sent}");
    server.abort();
}

#[tokio::test]
async fn claude_parameters_keep_the_foreign_destination_format_refusal() {
    let upstream = StreamUpstream::start([]).await;
    let (_, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  openai-compatibility:\n    - {{name: mock-openai, base-url: '{}/v1', keys: [{{api-key: sk-fixture}}], models: [{{name: chat-upstream}}]}}\n",
        upstream.url()
    )).await;
    let extra = json!({"output_config":{"format":{"type":"json_object"}}});
    let (status, answer) = Client::Claude.post(addr, "chat-upstream", false, &extra).await;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(status, 400, "{answer}");
    assert_eq!(
        answer["error"]["message"], "Invalid request: unsupported request semantics",
        "{answer}"
    );
    assert_eq!(upstream.requests(), 0);
    server.abort();
}

async fn registered_web_search(client: Client, options: Value) {
    let upstream = StreamUpstream::start([Reply::sse(SSE)]).await;
    let (rt, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  claude:\n    - {{base-url: '{}', keys: [{{api-key: sk-fixture, native-tool-search: true}}]}}\n",
        upstream.url()
    )).await;
    crate::install_registry(&rt);
    let mut body = client.body(NEW, false, &json!({}));
    body.as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    let (status, answer) = client.post_body(addr, NEW, false, &body).await;
    server.abort();
    assert_eq!(status, 200, "{answer}");
    let sent: Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(sent["tools"][0]["type"], "web_search_20250305", "{sent}");
    assert_eq!(sent["tools"][0]["name"], "web_search");
}

#[tokio::test]
async fn responses_registered_web_search() {
    registered_web_search(Client::Responses, json!({"tools":[{"type":"web_search"}]})).await;
}

#[tokio::test]
async fn chat_registered_web_search() {
    registered_web_search(Client::Chat, json!({"web_search_options":{}})).await;
}

#[tokio::test]
async fn gemini_registered_web_search() {
    registered_web_search(Client::Gemini, json!({"tools":[{"googleSearch":{}}]})).await;
}

#[tokio::test]
async fn claude_continues_after_a_foreign_search() {
    let upstream = StreamUpstream::start([Reply::json(MESSAGE)]).await;
    let (addr, server) = gateway(&upstream).await;
    let extra = json!({"messages":[
        {"role":"user","content":"search"},
        {"role":"assistant","content":[
            {"type":"server_tool_use","id":"srvtoolu_x","name":"web_search","input":{"query":"weather"}},
            {"type":"web_search_tool_result","tool_use_id":"srvtoolu_x","content":[
                {"type":"web_search_result","url":"https://example.invalid","title":"weather","encrypted_content":""}
            ]},
            {"type":"text","text":"Sunny.","citations":[
                {"type":"web_search_result_location","url":"https://example.invalid","title":"weather","cited_text":"Sunny"}
            ]}
        ]},
        {"role":"user","content":"And tomorrow?"}
    ]});
    let (status, answer) = Client::Claude.post(addr, NEW, false, &extra).await;
    assert_eq!(status, 200, "{answer}");
    let sent: Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    let parts = &sent["messages"][1]["content"];
    assert_eq!(parts[0], extra["messages"][1]["content"][0]);
    assert_eq!(
        parts[1],
        json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_x","content":[]})
    );
    assert_eq!(parts[2]["text"], "Sunny.");
    assert!(parts[2].get("citations").is_none());
    server.abort();
}

#[path = "claude_cut_search.rs"]
mod claude_cut_search;

#[path = "cut_call.rs"]
mod cut_call;

#[path = "replayed_cut_call.rs"]
mod replayed_cut_call;
