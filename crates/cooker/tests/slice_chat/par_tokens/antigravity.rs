//! Antigravity usage and blocked answers.

use super::*;

/// Antigravity's two buffered paths: one answer, and a merged stream.
const ANTIGRAVITY: [&str; 2] = ["gemini-3-flash", "claude-sonnet-4-6"];

/// Streams and merged answers use upstream counts. A single buffered answer uses the
/// translated counts, which have format-specific cache and reasoning details.
fn cases(usage: &Value, tokens: Value, debit: u64) -> Vec<Case> {
    let mut cases = Vec::new();
    for model in ANTIGRAVITY {
        let reply = |_: &str, stream: bool| antigravity_reply(usage, stream || model != ANTIGRAVITY[0]);
        cases.extend(every_client(model, "antigravity", model, reply, &tokens, debit));
    }
    for case in cases
        .iter_mut()
        .filter(|case| !case.stream && case.model == ANTIGRAVITY[0])
    {
        if case.path == MESSAGES {
            case.tokens.as_object_mut().unwrap().remove("reasoning_tokens");
        } else if case.tokens["cache_read_tokens_present"] == false {
            case.tokens["cache_read_tokens"] = json!(0);
            case.tokens["cache_read_tokens_present"] = json!(true);
        }
    }
    cases
}

/// The prompt includes the 40 cached tokens. The seven tool tokens are additional input.
#[test]
fn antigravity_usage_counts_tool_prompts_as_input() {
    let usage = gemini_usage(true);
    let tokens = json!({"input_tokens":107,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":177});
    let mut cases = cases(&usage, tokens, 177);
    for case in cases.iter_mut().filter(|case| case.path == MESSAGES) {
        case.told = json!({"input_tokens":67,"cache_read_input_tokens":40,"output_tokens":70});
    }
    check(cases);
}

fn antigravity_reply(usage: &Value, stream: bool) -> Reply {
    let last = json!({"response":gemini_body(Some(usage))});
    if stream {
        sse(&[json!({"response":gemini_body(None)}), last])
    } else {
        json_reply(last)
    }
}

#[test]
fn antigravity_responses_without_a_total_is_charged() {
    let usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20});
    let tokens = json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens_present":false,"total_tokens":170});
    let mut cases = cases(&usage, tokens, 170);
    cases.retain(|case| case.path == RESPONSES);
    for case in &mut cases {
        case.told = json!({"input_tokens":100,"output_tokens":70,"total_tokens":170});
    }
    check(cases);
}

/// The tool-use prompt is part of the total the upstream left out.
#[test]
fn antigravity_tool_use_without_a_total_is_charged() {
    let usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20,
        "toolUsePromptTokenCount":7});
    let tokens = json!({"input_tokens":107,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens_present":false,"total_tokens":177});
    let mut cases = cases(&usage, tokens, 177);
    cases.retain(|case| case.path != CHAT);
    check(cases);
}

/// An upstream that reports zero output tokens beside a tool-use prompt.
#[test]
fn antigravity_messages_output_is_not_derived_from_the_total() {
    let usage = json!({"promptTokenCount":100,"cachedContentTokenCount":40,"candidatesTokenCount":0,
        "thoughtsTokenCount":0,"toolUsePromptTokenCount":7,"totalTokenCount":107});
    let tokens = json!({"input_tokens":107,"output_tokens":0,"reasoning_tokens":0,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":107});
    let mut cases = cases(&usage, tokens, 107);
    cases.retain(|case| case.path == MESSAGES);
    for case in &mut cases {
        case.told = json!({"input_tokens":67,"cache_read_input_tokens":40,"output_tokens":0});
    }
    check(cases);
}

#[test]
fn antigravity_compaction_without_a_total_is_charged() {
    let usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20});
    check(vec![Case {
        label: "compact".into(),
        family: "antigravity",
        model: ANTIGRAVITY[0],
        path: COMPACT,
        stream: false,
        reply: antigravity_reply(&usage, false),
        // The summary's usage carries zero details, whatever the upstream reported.
        tokens: json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":0,
            "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":170}),
        debit: 170,
        told: json!({"input_tokens":100,"output_tokens":70,"total_tokens":170}),
    }]);
}

#[test]
fn antigravity_split_usage_charges_a_successful_answer() {
    let model = ANTIGRAVITY[1];
    for tool in [0, 7] {
        let mut first = gemini_body(None);
        first["usageMetadata"] = json!({"promptTokenCount":100_000});
        if tool != 0 {
            first["usageMetadata"]["toolUsePromptTokenCount"] = json!(tool);
        }
        let last = gemini_body(Some(&json!({"candidatesTokenCount":1000})));
        let upstream = sse(&[json!({"response":first}), json!({"response":last})]);
        for stream in [false, true] {
            for usd in [false, true] {
                let mock = Mock::start(vec![upstream.clone()]);
                let service = start_with_limit("antigravity", model, &mock, usd);
                let body = json!({"model":model,"input":"hi","stream":stream,"max_output_tokens":100});
                let reply = http::post_to(service.port, RESPONSES, Some(CLIENT_KEY), &[], &body.to_string());
                assert_eq!(reply.status, 200, "{}", reply.body);
                assert!(reply.body.contains("hi"), "{}", reply.body);
                let debit = if usd { (102_000 + tool) * 1000 } else { 101_000 + tool };
                let deadline = Instant::now() + WAIT;
                let used = loop {
                    let used = service.used(CLIENT_KEY);
                    if used != 0 || Instant::now() >= deadline {
                        break used;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                };
                assert_eq!(used, debit, "stream={stream}, usd={usd}, tool={tool}");
            }
        }
    }
}

fn blocked_prompt(path: &str, model: &str, stream: bool) -> http::Response {
    let blocked = json!({"response":{
        "promptFeedback":{"blockReason":"OTHER"},
        "usageMetadata":{"promptTokenCount":8,"totalTokenCount":8},
    }});
    let upstream = if stream || model == ANTIGRAVITY[1] {
        sse(&[blocked])
    } else {
        json_reply(blocked)
    };
    let mock = Mock::start(vec![upstream]);
    let service = start("antigravity", model, &mock);
    let mut body = json!({"model":model,"stream":stream});
    if path == RESPONSES {
        body["input"] = json!("hi");
        body["max_output_tokens"] = json!(100);
    } else if path == CHAT {
        body["messages"] = json!([{"role":"user","content":"hi"}]);
    } else {
        body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
    }
    let reply = http::post_to(service.port, path, Some(CLIENT_KEY), &[], &body.to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply
}

fn events(reply: &http::Response) -> impl Iterator<Item = Value> {
    reply
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
}

fn assert_filtered(response: &Value) {
    assert_eq!(response["status"], "incomplete", "{response}");
    assert_eq!(response["incomplete_details"]["reason"], "content_filter", "{response}");
    assert_eq!(response["output"], json!([]), "{response}");
}

#[test]
fn antigravity_blocked_prompt_responses_buffered() {
    for model in ANTIGRAVITY {
        assert_filtered(&blocked_prompt(RESPONSES, model, false).json());
    }
}

#[test]
fn antigravity_blocked_prompt_responses_streamed() {
    let reply = blocked_prompt(RESPONSES, ANTIGRAVITY[0], true);
    let finished = events(&reply).last().expect("terminal Responses event");
    assert_eq!(finished["type"], "response.incomplete", "{finished}");
    assert_filtered(&finished["response"]);
}

#[test]
fn antigravity_blocked_prompt_chat_streamed() {
    let reply = blocked_prompt(CHAT, ANTIGRAVITY[0], true);
    assert!(reply.body.trim_end().ends_with("data: [DONE]"), "{}", reply.body);
    let finish = events(&reply)
        .find(|event| event["choices"][0]["finish_reason"].is_string())
        .expect("terminal Chat chunk");
    assert_eq!(finish["choices"][0]["finish_reason"], "content_filter", "{finish}");
}

#[test]
fn antigravity_blocked_prompt_gemini_streamed() {
    let model = ANTIGRAVITY[0];
    let path = format!("/v1beta/models/{model}:streamGenerateContent?alt=sse");
    let reply = blocked_prompt(&path, model, true);
    let events: Vec<_> = events(&reply).collect();
    assert_eq!(events[0]["promptFeedback"]["blockReason"], "OTHER", "{}", reply.body);
    assert!(
        events.iter().all(|event| event.get("candidates").is_none()),
        "a blocked prompt got an answer: {}",
        reply.body
    );
}

fn ag_media_upstream_parts(path: &str, content: Value) -> Value {
    let model = ANTIGRAVITY[0];
    let usage = json!({"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5});
    let mock = Mock::start(vec![antigravity_reply(&usage, false)]);
    let service = start("antigravity", model, &mock);
    let body = json!({"model":model,"max_tokens":100,"messages":[{"role":"user","content":content}]});
    let reply = http::post_to(service.port, path, Some(CLIENT_KEY), &[], &body.to_string());
    assert_eq!(reply.status, 200, "{}\n{}", reply.body, service.log());
    super::super::service::upstream_body(&mock.seen()[0])["request"]["contents"][0]["parts"].clone()
}

#[test]
fn ag_media_chat_router_forwards_remote_media() {
    let image = "https://images.example.invalid/photo.webp";
    let pdf = "https://docs.example.invalid/scan.pdf";
    let parts = ag_media_upstream_parts(
        CHAT,
        json!([
            {"type":"image_url","image_url":{"url":image}},
            {"type":"image_url","image_url":{"url":pdf}}
        ]),
    );
    assert_eq!(
        parts,
        json!([
            {"file_data":{"mime_type":"image/webp","file_uri":image}},
            {"file_data":{"mime_type":"application/pdf","file_uri":pdf}}
        ])
    );
}

#[test]
fn ag_media_messages_router_forwards_text_document_and_remote_media() {
    let image = "https://images.example.invalid/render";
    let pdf = "https://docs.example.invalid/scan.pdf";
    let parts = ag_media_upstream_parts(
        MESSAGES,
        json!([
            {"type":"document","title":"Notes","context":"From Tuesday",
             "source":{"type":"text","media_type":"text/plain","data":"The meeting moved."}},
            {"type":"image","source":{"type":"url","url":image}},
            {"type":"document","source":{"type":"url","url":pdf}},
            {"type":"text","text":"What changed?"}
        ]),
    );
    assert_eq!(
        parts,
        json!([
            {"text":"Notes"},{"text":"From Tuesday"},{"text":"The meeting moved."},
            {"file_data":{"mime_type":"image/png","file_uri":image}},
            {"file_data":{"mime_type":"application/pdf","file_uri":pdf}},
            {"text":"What changed?"}
        ])
    );
}
