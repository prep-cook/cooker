//! Generation from every client protocol, xAI's line rules, any split of the body, the
//! native compact and the selector.

use super::*;

#[path = "flow/search_tools.rs"]
mod search_tools;

const CHAT: &str = r#"{"model":"grok-4.3","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#;
const RESPONSES: &str = r#"{"model":"grok-4.3","stream":true,"input":"hi"}"#;
const ANTHROPIC: &str =
    r#"{"model":"grok-4.3","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
const GEMINI: &str = r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;

#[tokio::test]
async fn request_controls_are_preserved_or_refused_before_send() {
    for client in [Client::Chat, Client::Responses, Client::Anthropic, Client::Gemini] {
        let controls: &[(Value, bool)] = match client {
            Client::Chat | Client::Responses => &[
                (json!({"safety_identifier":"hashed-user"}), true),
                (json!({"parallel_tool_calls":false}), true),
                (
                    json!({"search_parameters":{"mode":"on","sources":[{"type":"x"}]}}),
                    true,
                ),
                (json!({"n":2}), false),
                (json!({"web_search_options":{"search_context_size":"high"}}), false),
                (json!({"logprobs":true}), false),
            ],
            Client::Anthropic => &[],
            Client::Gemini => &[
                (json!({"generationConfig":{"candidateCount":2}}), false),
                (json!({"generation_config":{"candidate_count":2}}), false),
                (json!({"generationConfig":{"responseLogprobs":true}}), false),
                (json!({"generation_config":{"response_logprobs":true}}), false),
            ],
        };
        for (control, accepted) in controls {
            let mut body: Value = serde_json::from_str(match client {
                Client::Chat => CHAT,
                Client::Responses => RESPONSES,
                Client::Anthropic => ANTHROPIC,
                Client::Gemini => GEMINI,
            })
            .unwrap();
            if matches!(client, Client::Chat | Client::Responses) {
                body["tools"] = match client {
                    Client::Chat => json!([{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}]),
                    _ => json!([{"type":"function","name":"f","parameters":{"type":"object"}}]),
                };
            }
            body.as_object_mut()
                .unwrap()
                .extend(control.as_object().unwrap().clone());
            let streams = Streams::new();
            let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
            let result = match run(&streams, &upstream, client, &body.to_string(), 7).await.started {
                Ok(started) => produce(&streams, started).await.0,
                Err(error) => Err(error),
            };
            if *accepted {
                result.unwrap();
                let sent = json_body(&upstream.captured()[0]);
                for (key, value) in control.as_object().unwrap() {
                    assert_eq!(&sent[key], value, "{client:?}: {key}");
                }
            } else {
                assert!(result.is_err(), "{client:?}: {control}");
                assert!(upstream.captured().is_empty(), "{client:?}: {control}");
            }
        }
    }
}

/// xAI answers 200 to these and ignores them, so a client that always sends them gets its answer.
#[tokio::test]
async fn hints_xai_ignores_are_left_out() {
    let openai = json!({"seed":42,"stop":["END"],"presence_penalty":0.5,"frequency_penalty":0.5,"logit_bias":{"42":1}});
    for (client, request, hints) in [
        (Client::Chat, CHAT, openai.clone()),
        (Client::Responses, RESPONSES, openai),
        (Client::Anthropic, ANTHROPIC, json!({"stop_sequences":["END"]})),
        (
            Client::Gemini,
            GEMINI,
            json!({"generationConfig":{"seed":42,"stopSequences":["END"],"presencePenalty":0.5,"frequencyPenalty":0.5}}),
        ),
        (
            Client::Gemini,
            GEMINI,
            json!({"generation_config":{"seed":42,"stop_sequences":["END"],"presence_penalty":0.5,"frequency_penalty":0.5}}),
        ),
    ] {
        let mut sent = Vec::new();
        for hints in [json!({}), hints] {
            let mut body: Value = serde_json::from_str(request).unwrap();
            body.as_object_mut().unwrap().extend(hints.as_object().unwrap().clone());
            let streams = Streams::new();
            let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
            let run = run(&streams, &upstream, client, &body.to_string(), 7).await;
            let started = run.started.unwrap_or_else(|error| panic!("{client:?}: {error:?}"));
            produce(&streams, started).await.0.unwrap();
            sent.push(json_body(&upstream.captured()[0]));
        }
        assert_eq!(sent[0], sent[1], "{client:?}");
    }
}

#[tokio::test]
async fn json_mode_reaches_xai_as_text_format() {
    for (client, request, control) in [
        (Client::Chat, CHAT, json!({"response_format":{"type":"json_object"}})),
        (
            Client::Responses,
            RESPONSES,
            json!({"text":{"format":{"type":"json_object"}}}),
        ),
        (
            Client::Gemini,
            GEMINI,
            json!({"generationConfig":{"responseMimeType":"application/json"}}),
        ),
    ] {
        let mut body: Value = serde_json::from_str(request).unwrap();
        body.as_object_mut()
            .unwrap()
            .extend(control.as_object().unwrap().clone());
        let streams = Streams::new();
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let run = run(&streams, &upstream, client, &body.to_string(), 7).await;
        let started = run.started.unwrap_or_else(|error| panic!("{client:?}: {error:?}"));
        produce(&streams, started).await.0.unwrap();
        let sent = json_body(&upstream.captured()[0]);
        assert_eq!(sent["text"]["format"], json!({"type":"json_object"}), "{client:?}");
    }
}

#[tokio::test]
async fn function_tools_are_never_truncated() {
    for client in [Client::Chat, Client::Responses] {
        for count in [201, 1000, 1001] {
            let mut body: Value = serde_json::from_str(match client {
                Client::Chat => CHAT,
                _ => RESPONSES,
            })
            .unwrap();
            let tools: Vec<Value> = (0..count)
                .map(|i| {
                    let function = json!({"name":format!("f{i}"),"parameters":{"type":"object"}});
                    match client {
                        Client::Chat => json!({"type":"function","function":function}),
                        _ => json!({"type":"function","name":function["name"],"parameters":function["parameters"]}),
                    }
                })
                .collect();
            body["tools"] = json!(tools);
            let streams = Streams::with_limits(4096, 64 * 1024 * 1024);
            let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
            let result = match run(&streams, &upstream, client, &body.to_string(), 8192).await.started {
                Ok(started) => produce(&streams, started).await.0,
                Err(error) => Err(error),
            };
            if count > 1000 {
                assert!(result.is_err(), "{client:?}: {count}");
                assert!(upstream.captured().is_empty());
            } else {
                result.unwrap();
                let sent = json_body(&upstream.captured()[0]);
                let names: Vec<_> = sent["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["name"].as_str().unwrap())
                    .collect();
                let expected: Vec<_> = (0..count).map(|i| format!("f{i}")).collect();
                assert_eq!(names, expected, "{client:?}: {count}");
            }
        }
    }
}

/// Every client protocol goes upstream as a streamed Responses request with the API key, and
/// every client egress accepts the canonical response, streamed and buffered. A client that
/// does not stream still gets a streamed upstream.
#[tokio::test]
async fn every_client_protocol_streams_upstream_and_comes_back() {
    for (client, body) in [
        (Client::Chat, CHAT),
        (Client::Responses, RESPONSES),
        (Client::Anthropic, ANTHROPIC),
        (Client::Gemini, GEMINI),
        (
            Client::Chat,
            r#"{"model":"m","stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
        ),
    ] {
        let streams = Streams::new();
        let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
        let run = run(&streams, &upstream, client, body, 5).await;
        let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
        outcome.unwrap();
        assert_eq!(published.terminal, Some(Terminal::Done), "{client:?}");
        let captured = &upstream.captured()[0];
        assert_eq!(
            (captured.method.as_str(), captured.path.as_str()),
            ("POST", "/v1/responses")
        );
        assert_eq!(captured.header("authorization"), Some("Bearer xai-test-key"));
        assert_eq!(captured.header("accept"), Some("text/event-stream"));
        assert_eq!(captured.header("connection"), Some("Keep-Alive"));
        let sent = json_body(captured);
        assert_eq!(sent["model"], MODEL, "{client:?}: {sent}");
        assert_eq!(sent["stream"], true, "{client:?}: {sent}");
        assert_eq!(sent["store"], false, "{client:?}: {sent}");
        assert_eq!(
            sent["include"],
            json!(["reasoning.encrypted_content"]),
            "{client:?}: {sent}"
        );
        assert!(sent["input"].to_string().contains("hi"), "{client:?}: {sent}");
        for mode in [BodyMode::Streaming, BodyMode::Buffered] {
            assert_every_egress(&streams, &mut owner, mode);
        }
    }
}

fn assert_every_egress(streams: &Streams, owner: &mut Writer, mode: BodyMode) {
    let id = identity(Direction::Response);
    let op = Operation::Generate;
    let mut out = ck_translate::chat::egress::Egress::new(owner, id, op, mode, true, |_| {}).unwrap();
    let text = deliver(streams, owner, &mut out);
    assert!(text.contains("hel") && text.contains("stop"), "chat: {text}");
    let mut out = anthropic::egress::Egress::new(owner, id, op, mode, |_| {}).unwrap();
    let text = deliver(streams, owner, &mut out);
    assert!(text.contains("hel") && text.contains("end_turn"), "anthropic: {text}");
    let mut out = crate::support::responses_egress(owner, op, mode).unwrap();
    let text = deliver(streams, owner, &mut out);
    assert!(text.contains("hel") && text.contains("completed"), "responses: {text}");
    let mut out = gemini::egress::Egress::new(owner, id, op, mode, |_| {}).unwrap();
    let text = deliver(streams, owner, &mut out);
    assert!(text.contains("hel") && text.contains("STOP"), "gemini: {text}");
}

/// The canonical stream does not depend on how the body was split, a completion whose
/// `output` is empty included, and a streamed Responses client gets xAI's terminal event, then
/// `data: [DONE]` once, whether the sentinel came with the terminal event, in its own chunk or
/// byte by byte.
#[tokio::test]
async fn any_split_gives_the_same_records() {
    for terminal in [sse(), sse_with(json!([]))] {
        let body = terminal.clone() + "data: [DONE]\n\n";
        let mut seen = Vec::new();
        for reply in [
            Reply::sse(body.clone()),
            Reply::sse(body.clone()).throttle(terminal.len(), std::time::Duration::ZERO),
            Reply::sse(body.clone()).byte_at_a_time(),
        ] {
            let streams = Streams::new();
            let upstream = StreamUpstream::start([reply]).await;
            let run = run(&streams, &upstream, Client::Responses, RESPONSES, 64).await;
            let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
            outcome.unwrap();
            seen.push(records(&published));
            let mut egress =
                crate::support::responses_egress(&mut owner, Operation::Generate, BodyMode::Streaming).unwrap();
            let out = deliver(&streams, &mut owner, &mut egress);
            let tail = out.rsplit("event: ").next().unwrap();
            assert!(
                tail.starts_with("response.completed\n") && tail.ends_with("}\n\ndata: [DONE]\n\n"),
                "{out}"
            );
            assert_eq!(out.matches("[DONE]").count(), 1, "{out}");
        }
        assert!(seen.iter().all(|records| *records == seen[0]), "{seen:#?}");
    }
}

/// A completion with an empty `output` (as Grok sends it), or none, gets the announced items,
/// from the response stream's scratch, so a buffered client sees its message.
#[tokio::test]
async fn an_empty_completion_gets_the_announced_items() {
    let mut absent = response("completed", json!([]));
    absent.as_object_mut().unwrap().remove("output");
    let without = message_events() + &event(json!({"type":"response.completed","response":absent}));
    for body in [sse_with(json!([])), without] {
        let streams = Streams::new();
        let upstream = StreamUpstream::start([Reply::sse(body)]).await;
        let run = run(&streams, &upstream, Client::Responses, RESPONSES, 64).await;
        let (outcome, _, mut owner) = produce(&streams, run.started.unwrap()).await;
        outcome.unwrap();
        let out = responses_json(&streams, &mut owner);
        assert_eq!(out["output"], json!([message("hello")]), "{out}");
    }
}

/// Native reasoning text keeps its event type and content index.
#[tokio::test]
async fn reasoning_text_keeps_native_content() {
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"content":[{"type":"reasoning_text","text":"think"}],"encrypted_content":"enc"});
    let body = [
        event(json!({"type":"response.created","response":response("in_progress", json!([]))})),
        event(
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}),
        ),
        event(
            json!({"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"content_index":0,"delta":"think"}),
        ),
        event(
            json!({"type":"response.reasoning_text.done","item_id":"rs_1","output_index":0,"content_index":0,"text":"think"}),
        ),
        event(json!({"type":"response.output_item.done","output_index":0,"item":reasoning})),
        event(json!({"type":"response.completed","response":response("completed", json!([reasoning]))})),
    ]
    .concat();
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
    let run = run(&streams, &upstream, Client::Responses, RESPONSES, 64).await;
    let (outcome, _, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let out = responses_json(&streams, &mut owner);
    assert_eq!(out["output"][0]["content"], reasoning["content"], "{out}");
    let mut egress = support::responses_egress(&mut owner, Operation::Generate, BodyMode::Streaming).unwrap();
    let text = deliver(&streams, &mut owner, &mut egress);
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect();
    for kind in ["response.reasoning_text.delta", "response.reasoning_text.done"] {
        let event = events.iter().find(|event| event["type"] == kind).expect(kind);
        assert_eq!(event["content_index"], 0);
        assert!(event.get("summary_index").is_none());
    }
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(body)]).await;
    let run = super::run(&streams, &upstream, Client::Gemini, GEMINI, 64).await;
    let (outcome, _, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let (id, mode) = (identity(Direction::Response), BodyMode::Streaming);
    let mut egress = gemini::egress::Egress::new(&mut owner, id, Operation::Generate, mode, |_| {}).unwrap();
    let out = deliver(&streams, &mut owner, &mut egress);
    assert!(out.contains("think") && out.contains("\"thought\":true"), "{out}");
}

#[tokio::test]
async fn reasoning_summary_text_reaches_a_gemini_client() {
    let deltas = ["reasoning ", "for Gemini"];
    let summary = deltas.concat();
    let part = json!({"type":"summary_text","text":summary});
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[part]});
    let body = [
        event(json!({"type":"response.created","response":response("in_progress", json!([]))})),
        event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}})),
        event(json!({"type":"response.reasoning_summary_part.added","item_id":"rs_1","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}})),
        event(json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":deltas[0]})),
        event(json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":deltas[1]})),
        event(json!({"type":"response.reasoning_summary_text.done","item_id":"rs_1","output_index":0,"summary_index":0,"text":summary})),
        event(json!({"type":"response.reasoning_summary_part.done","item_id":"rs_1","output_index":0,"summary_index":0,"part":part})),
        event(json!({"type":"response.output_item.done","output_index":0,"item":reasoning})),
        event(json!({"type":"response.completed","response":response("completed", json!([reasoning]))})),
    ].concat();
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(body)]).await;
    let run = super::run(&streams, &upstream, Client::Gemini, GEMINI, 64).await;
    let (outcome, _, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let (id, mode) = (identity(Direction::Response), BodyMode::Streaming);
    let mut egress = gemini::egress::Egress::new(&mut owner, id, Operation::Generate, mode, |_| {}).unwrap();
    let out = deliver(&streams, &mut owner, &mut egress);
    let chunks = out.lines().filter_map(|line| line.strip_prefix("data: "));
    let parts: Vec<Value> = chunks
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
        .flat_map(|chunk| {
            chunk["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    let thoughts: Vec<_> = parts
        .iter()
        .filter(|part| part["thought"] == true)
        .filter_map(|part| part["text"].as_str())
        .filter(|text| !text.is_empty())
        .collect();
    assert_eq!(thoughts, deltas, "{out}");
}

/// Compact is xAI's native `/responses/compact`, buffered, without stream flag or tools. The
/// payload rules run after the fields it drops, so a configured `top_k` is sent.
#[tokio::test]
async fn compact_goes_to_the_native_compact() {
    let compaction = r#"{"id":"cmp_1","object":"response.compaction","created_at":4,"model":"grok-4.3","output":[{"id":"c","type":"compaction","encrypted_content":"secret"}],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}"#;
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::json(compaction)]).await;
    let body = r#"{"model":"grok-4.3","input":[{"role":"user","content":"hi"}],"previous_response_id":"resp_0"}"#;
    let input = (body, 64, Sessions::default());
    let mut exchange = exchange(&upstream);
    exchange.cfg = ck_config::Config::parse(
        "requests:\n  payload:\n    override:\n      - models: [{name: \"*\"}]\n        params: {top_k: 10}\n",
    )
    .unwrap();
    let run = run_on(
        &streams,
        &executors(),
        &exchange,
        Client::Responses,
        Operation::Compact,
        input,
    )
    .await;
    let (outcome, published, _) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    let captured = &upstream.captured()[0];
    assert_eq!(captured.path, "/v1/responses/compact");
    assert_eq!(captured.header("accept"), Some("application/json"));
    let sent = json_body(captured);
    assert!(sent.get("stream").is_none() && sent.get("tools").is_none(), "{sent}");
    assert_eq!(sent["top_k"], 10, "{sent}");
    assert_eq!(sent["previous_response_id"], "resp_0", "{sent}");
    assert!(records(&published).iter().any(|r| r.contains("secret")));
}

/// Every usage and capture call, by name.
#[derive(Default)]
struct Observed(std::sync::Mutex<Vec<String>>);

impl Observed {
    fn push(&self, call: String) {
        self.0.lock().unwrap().push(call);
    }
}

impl ck_provider::exec::UsageObserver for Observed {
    fn request(&self, _format: ck_provider::format::Format, _payload: &[u8]) {
        self.push("request".into());
    }
    fn request_for(&self, identifier: &str, payload: &[u8]) {
        self.push(format!("request {identifier} {}", String::from_utf8_lossy(payload)));
    }
    fn upstream_model(&self, model: &str) {
        self.push(format!("upstream_model {model}"));
    }
    fn round_trip_started(&self) {
        self.push("round_trip_started".into());
    }
    fn first_byte(&self) {
        self.push("first_byte".into());
    }
}

impl ck_provider::exec::CaptureObserver for Observed {
    fn record(&self, event: ck_provider::exec::CaptureEvent<'_>) {
        let name = match event {
            ck_provider::exec::CaptureEvent::Request(request) => format!("capture request {}", request.url),
            ck_provider::exec::CaptureEvent::ResponseMetadata(status, _) => format!("capture metadata {status}"),
            ck_provider::exec::CaptureEvent::ResponseChunk(_) => "capture chunk".into(),
            _ => "capture other".into(),
        };
        self.push(name);
    }
}

/// The executor reports the request-side facts and captures the exchange; the
/// response's usage comes from the canonical stream.
#[tokio::test]
async fn request_side_facts_reach_the_usage_sink() {
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(sse())]).await;
    let mut exchange = exchange(&upstream);
    let observed = std::sync::Arc::new(Observed::default());
    let capture = ck_provider::exec::CaptureSink::new(observed.clone());
    exchange.usage = ck_provider::exec::UsageSink::new(observed.clone()).with_capture(capture);
    let input = (RESPONSES, 64, Sessions::default());
    let run = run_on(
        &streams,
        &executors(),
        &exchange,
        Client::Responses,
        Operation::Generate,
        input,
    )
    .await;
    let (outcome, _, _) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let calls = observed.0.lock().unwrap().clone();
    let wire = String::from_utf8(upstream.captured()[0].body.clone()).unwrap();
    let url = format!("{}/v1/responses", upstream.url());
    for call in [
        format!("request xai {wire}"),
        format!("upstream_model {MODEL}"),
        "round_trip_started".into(),
        format!("capture request {url}"),
        "capture metadata 200".into(),
        "first_byte".into(),
        "capture chunk".into(),
    ] {
        assert!(calls.contains(&call), "{call} missing from {calls:?}");
    }
}

/// The selector sends xAI credentials through this executor.
#[test]
fn the_selector_has_an_xai_arm() {
    let exchange = Exchange::new(credential("http://127.0.0.1:1/v1"), MODEL, "/v1/responses");
    assert_eq!(executors().destination(&exchange.attempt()), Some("xai"));
}
