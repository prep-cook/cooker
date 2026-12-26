//! The image tool of a Codex request outside the Images endpoints: its tokens are charged and
//! recorded beside the model's, and the client's `usage` is the model's alone.
use super::images::{model_and_tool, record_totals, tool_response, tool_service, tool_service_with};
use super::*;
use serde_json::Value;

const ACCOUNT: &str = "{api-key: sk-fixture-1}";

/// The upstream stream that ends with `response`.
fn upstream(response: &Value) -> Mock {
    let kind = format!("response.{}", response["status"].as_str().unwrap());
    Mock::start(vec![Reply::Sse {
        events: vec![json!({"type":kind,"response":response}).to_string()],
        hold_before: None,
        truncate: false,
    }])
}

/// A completed response with a text, after `items`: 11 tokens of the model and 1,106 of the tool.
fn completed(items: &[Value]) -> Value {
    let mut output = items.to_vec();
    output.push(
        json!({"type":"message","id":"msg_1","status":"completed","role":"assistant",
        "content":[{"type":"output_text","text":"done","annotations":[]}]}),
    );
    let mut response = tool_response("completed");
    response["id"] = json!("up_1");
    response["object"] = json!("response");
    response["model"] = json!("gpt-5.4");
    response["output"] = json!(output);
    response
}

fn image() -> Value {
    json!({"type":"image_generation_call","id":"ig_1","status":"completed","result":"AAEC"})
}

/// Sends `client`'s request. The `plain` one is a Responses request without the image tool.
fn ask(service: &Service, client: &str, stream: bool) -> Response {
    let messages = json!([{"role":"user","content":"draw a cat"}]);
    let (path, mut body) = match client {
        "responses" => (
            "/v1/responses",
            json!({"model":"painter","stream":stream,"input":"draw a cat","tools":[{"type":"image_generation"}]}),
        ),
        "plain" => (
            "/v1/responses",
            json!({"model":"painter","stream":stream,"input":"hello"}),
        ),
        "chat" => (
            "/v1/chat/completions",
            json!({"model":"painter","stream":stream,"messages":messages}),
        ),
        "claude" => (
            "/v1/messages",
            json!({"model":"painter","max_tokens":64,"stream":stream,"messages":messages}),
        ),
        "gemini" => (
            if stream {
                "/v1beta/models/painter:streamGenerateContent?alt=sse"
            } else {
                "/v1beta/models/painter:generateContent"
            },
            json!({"contents":[{"role":"user","parts":[{"text":"draw a cat"}]}]}),
        ),
        _ => unreachable!("{client}"),
    };
    if client == "chat" && stream {
        body["stream_options"] = json!({"include_usage":true});
    }
    http::post_to(service.port, path, Some(CLIENT_KEY), &[], &body.to_string())
}

/// The JSON values of an answer: the body, or each event of a stream.
fn values(reply: &Response, stream: bool) -> Vec<Value> {
    assert_eq!(reply.status, 200, "{}", reply.body);
    if !stream {
        return vec![reply.json()];
    }
    reply
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

/// Asserts one attempt with the usage records `rows` that took `charge` from the limit.
fn assert_settled(mut service: Service, mock: &Mock, rows: &[(String, Option<u64>)], charge: u64) {
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(record_totals(&service), rows);
    assert_eq!(charges(&attempts(&service, 1)), [charge]);
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 10_000 - charge);
}

#[test]
fn a_responses_request_is_charged_once_for_the_model_and_the_image_tool() {
    let answer = completed(&[image()]);
    for stream in [false, true] {
        let mock = upstream(&answer);
        let service = tool_service(&mock, ACCOUNT);
        let last = values(&ask(&service, "responses", stream), stream).pop().unwrap();
        let response = if stream { &last["response"] } else { &last };
        assert_eq!(response["output"][0]["result"], "AAEC", "{response}");
        assert_eq!(response["usage"]["input_tokens"], 5, "{response}");
        assert_eq!(response["usage"]["output_tokens"], 6, "{response}");
        assert_eq!(response["usage"]["total_tokens"], 11, "{response}");
        assert_eq!(response["tool_usage"], answer["tool_usage"], "{response}");
        assert_settled(service, &mock, &model_and_tool(), 1117);
    }
}

#[test]
fn other_clients_are_told_the_models_usage_alone() {
    let answer = completed(&[image()]);
    for (client, usage, output) in [
        ("chat", "usage", "completion_tokens"),
        ("claude", "usage", "output_tokens"),
        ("gemini", "usageMetadata", "candidatesTokenCount"),
    ] {
        for stream in [false, true] {
            let mock = upstream(&answer);
            let service = tool_service(&mock, ACCOUNT);
            let answers = values(&ask(&service, client, stream), stream);
            let told: Vec<_> = answers
                .iter()
                .filter_map(|value| value[usage][output].as_u64())
                .collect();
            assert!(!told.is_empty(), "{client} {stream}: {answers:?}");
            assert!(told.iter().all(|tokens| *tokens == 6), "{client} {stream}: {answers:?}");
            assert_settled(service, &mock, &model_and_tool(), 1117);
        }
    }
}

#[test]
fn a_failed_responses_request_is_charged_for_the_image_tool() {
    let mut failed = tool_response("failed");
    failed["error"] = json!({"code":"image_content_policy_violation","message":"refused"});
    let mock = upstream(&failed);
    let service = tool_service(&mock, ACCOUNT);
    let reply = ask(&service, "responses", false);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_settled(service, &mock, &model_and_tool(), 1117);
}

/// With `stream-bootstrap-buffering` a failure before any output ends the attempt.
#[test]
fn a_held_failure_is_charged_for_the_image_tool_alone() {
    let mut failed = tool_response("failed");
    failed["error"] = json!({"code":"image_content_policy_violation","message":"refused"});
    failed.as_object_mut().unwrap().remove("usage");
    let mock = upstream(&failed);
    let service = tool_service_with(
        &mock,
        ACCOUNT,
        "upstream: {codex: {stream-bootstrap-buffering: true}}\n",
    );
    let reply = ask(&service, "responses", true);
    assert_eq!(reply.status, 400, "{}", reply.body);
    let rows = [(String::new(), None), ("tool:gpt-image-2".to_owned(), Some(1106))];
    assert_settled(service, &mock, &rows, 1106);
}

/// OpenAI writes an image report of zeros into every response.
#[test]
fn a_responses_request_without_the_image_tool_has_one_record() {
    let mut answer = completed(&[]);
    answer["tools"] = json!([]);
    answer["tool_usage"]["image_gen"] = json!({"input_tokens":0,"output_tokens":0,"total_tokens":0});
    for stream in [false, true] {
        let mock = upstream(&answer);
        let service = tool_service(&mock, ACCOUNT);
        values(&ask(&service, "plain", stream), stream);
        assert_settled(service, &mock, &[(String::new(), Some(11))], 11);
    }
}
