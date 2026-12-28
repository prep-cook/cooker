//! Route surface: what each client protocol is answered with and
//! what reaches the upstream.

use serde_json::{Value, json};

use super::par_http2::*;
use super::par_http2_models::{UNLISTED, friendly};
use crate::*;

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_model_list_cloaking_reads_the_shared_setting() {
    for (setting, want) in [
        ("", "claude-fable-5-dd-yldneirf"),
        ("upstream: {claude: {disable-cloaking-model-list: true}}\n", "friendly"),
    ] {
        let up = upstream(|sent, _| answer(&sent.body)).await;
        let models = format!("            - name: {MODEL}\n              alias: friendly\n");
        let tail = format!("{setting}{}", claude_models(&up.url, &[("fake-ok", models)]));
        let service = serve(&tail, 1000);
        let auth = format!("Bearer {CLIENT_KEY}");
        let headers = [("authorization", auth.as_str()), ("anthropic-version", "2023-06-01")];
        let got = get(&service, "/v1/models", &headers).await;
        let ids: Vec<Value> = got.json()["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].clone())
            .collect();
        assert!(ids.contains(&json!(want)), "{setting}: {ids:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_buffered_answers_carry_their_length() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let models: String = (0..40)
        .map(|i| format!("            - name: {MODEL}\n              alias: listed-model-number-{i}\n"))
        .collect();
    let service = serve(&claude_models(&up.url, &[("fake-ok", models)]), 1000);
    let auth = format!("Bearer {CLIENT_KEY}");
    let headers = [("authorization", auth.as_str()), ("anthropic-version", "2023-06-01")];
    let got = get(&service, "/v1/models", &headers).await;
    assert!(got.text.len() > 2048, "a large catalog: {}", got.text.len());
    assert_eq!(got.header("transfer-encoding"), "", "{:?}", got.headers);
    assert_eq!(got.header("content-length"), got.text.len().to_string());

    let got = get(&service, "/", &[]).await;
    assert_eq!(
        got.header("content-length"),
        got.text.len().to_string(),
        "{:?}",
        got.headers
    );

    let url = format!("http://127.0.0.1:{}/healthz", service.port);
    let got = read(wreq::Client::new().head(url)).await;
    assert_eq!(got.status, 200);
    let length = r#"{"status":"ok"}"#.len().to_string();
    assert_eq!(got.header("content-length"), length, "{:?}", got.headers);
    assert_eq!(got.text, "");

    let got = get(&service, "/v1/models", &[]).await;
    assert_eq!(got.status, 401);
    assert_eq!(got.header("content-type"), "application/json; charset=utf-8");
    assert_eq!(openai_error(&got)["error"]["type"], "authentication_error");
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_chat_streams_upstream_for_a_non_stream_client() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let service = serve(&claude(&up.url, &["fake-ok"]), 1000);
    let body = |stream: bool| {
        json!({"model":MODEL,"stream":stream,"max_tokens":5,"messages":[{"role":"user","content":"hello"}]}).to_string()
    };
    let got = post(&service, "/v1/chat/completions", &body(false)).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(got.header("content-type"), "application/json");
    assert_eq!(got.json()["object"], "chat.completion", "{}", got.text);
    assert_eq!(got.json()["choices"][0]["message"]["content"], "hi", "{}", got.text);
    let sent = up.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["stream"], true, "{}", sent[0].body);
    assert_eq!(sent[0].body["messages"][0]["role"], "user");
    let got =
        read(post_request(&service, "/v1/chat/completions", &body(true)).header("X-Ck-Stream-Cursor", "v1.e.0")).await;
    assert_eq!(got.header("content-type"), "text/event-stream");
    assert!(got.text.starts_with("data: {"), "{}", got.text);
    assert!(got.text.contains(r#""content":"hi""#), "{}", got.text);
    let last = got.text.trim_end().rsplit("\n\n").next().unwrap();
    assert!(last.starts_with("data: [DONE]\nid: v1.e."), "{}", got.text);
}

/// Go `cpa_trace.go`: selection time, auth index and a UUIDv7 request id.
#[tokio::test(flavor = "multi_thread")]
async fn par_http2_answers_carry_the_trace_id() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let service = serve(&claude(&up.url, &["fake-ok"]), 1000);
    let body = json!({"model":MODEL,"max_tokens":5,"messages":[{"role":"user","content":"hello"}]}).to_string();
    let got = post(&service, "/v1/chat/completions", &body).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let parts: Vec<&str> = got.header("x-ck-trace-id").splitn(3, '-').collect();
    assert_eq!(parts.len(), 3, "trace id: {:?}", got.headers);
    assert_eq!((parts[0].len(), parts[1].len()), (14, 16), "{parts:?}");
    assert_eq!(parts[2].as_bytes()[14], b'7', "UUIDv7: {parts:?}");
    assert_eq!(got.header("request-id"), "");
    let got = post(&service, "/v1/messages", &body).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(got.header("request-id").len(), 36, "{:?}", got.headers);
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_nothing_is_sent_before_the_upstream_answers() {
    let messages = format!(r#"{{"model":"{MODEL}","max_tokens":5,"messages":[{{"role":"user","content":"hi"}}]}}"#);
    let responses = format!(r#"{{"model":"{MODEL}","max_output_tokens":5,"input":"hi"}}"#);
    for (key, path, body, status) in [
        ("fake-held-ok", "/v1/chat/completions", &messages, 200),
        ("fake-held-ok", "/v1/messages", &messages, 200),
        ("fake-held-bad", "/v1/messages", &messages, 400),
        ("fake-held-ok", "/v1/responses", &responses, 200),
    ] {
        let up = upstream(|sent, _| match sent.key.as_str() {
            "fake-held-bad" => json_reply(
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad input"}}"#,
            ),
            _ => answer(&sent.body),
        })
        .await;
        let service = serve(&claude(&up.url, &[key]), 1000);
        let request = wreq::Client::new()
            .post(format!("http://127.0.0.1:{}{path}", service.port))
            .header("authorization", format!("Bearer {CLIENT_KEY}"))
            .body(body.clone())
            .send();
        let request = tokio::spawn(request);
        tokio::time::timeout(WAIT, up.arrived.notified())
            .await
            .expect("the request reached the upstream");
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert!(
            !request.is_finished(),
            "{path}: the response committed before the answer"
        );
        up.release.notify_one();
        let response = request.await.unwrap().unwrap();
        assert_eq!(response.status().as_u16(), status, "{path}");
        assert_eq!(response.headers()["content-type"], "application/json", "{path}");
        let text = response.text().await.unwrap();
        assert!(text.starts_with('{'), "{path}: {text:?}");
    }
}

/// One request of the decode table: its status, the upstream requests it sends, text the
/// client's answer holds and text the upstream body holds.
struct Row {
    path: String,
    body: String,
    status: u16,
    sends: usize,
    reply: &'static str,
    upstream: &'static str,
}

const CHAT: &str = "/v1/chat/completions";
const MESSAGES: &str = "/v1/messages";
const RESPONSES: &str = "/v1/responses";
const USER: &str = r#"{"role":"user","content":"hello"}"#;

fn ok(path: &str, body: String, reply: &'static str) -> Row {
    Row {
        path: path.into(),
        body,
        status: 200,
        sends: 1,
        reply,
        upstream: "",
    }
}

fn refused(path: &str, body: String, status: u16, reply: &'static str) -> Row {
    Row {
        path: path.into(),
        body,
        status,
        sends: 0,
        reply,
        upstream: "",
    }
}

fn accepted_rows() -> Vec<Row> {
    let chat = |extra: &str| format!(r#"{{"model":"{MODEL}","max_tokens":5{extra},"messages":[{USER}]}}"#);
    let responses = |extra: &str| format!(r#"{{"model":"{MODEL}","max_output_tokens":5{extra},"input":"hello"}}"#);
    let gemini = |method: &str| format!("/v1beta/models/{MODEL}:{method}");
    let contents =
        r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}],"generationConfig":{"maxOutputTokens":5}}"#;
    let signed = format!(
        r#"{{"model":"{MODEL}","max_tokens":5,"stream":true,"messages":[{{"role":"user","content":"q"}},{{"role":"assistant","content":[{{"type":"thinking","thinking":"t","signature":"sig-1"}},{{"type":"text","text":"a"}}]}},{USER}]}}"#
    );
    let turns = format!(
        r#"{{"model":"{MODEL}","max_output_tokens":5,"store":false,"stream":true,"input":[{USER},{{"role":"assistant","content":"earlier answer"}},{USER}]}}"#
    );
    let stream = r#","stream":true"#;
    vec![
        ok(CHAT, chat(""), r#""content":"hi""#),
        ok(CHAT, chat(stream), "data: [DONE]"),
        ok(MESSAGES, chat(""), r#""text":"hi""#),
        ok(MESSAGES, chat(stream), "event: message_stop"),
        ok(&gemini("generateContent"), contents.into(), r#""text":"hi""#),
        ok(&gemini("streamGenerateContent"), contents.into(), "[{"),
        ok(&gemini("streamGenerateContent?alt=sse"), contents.into(), "data: {"),
        Row {
            upstream: r#""signature":"sig-1""#,
            ..ok(MESSAGES, signed, "event: message_stop")
        },
        Row {
            upstream: r#""max_tokens":0"#,
            ..ok(
                MESSAGES,
                format!(r#"{{"model":"{MODEL}","max_tokens":0,"messages":[{USER}]}}"#),
                r#""text":"hi""#,
            )
        },
        Row {
            upstream: r#""effort":"low""#,
            ..ok(CHAT, chat(r#","reasoning_effort":"minimal""#), r#""content":"hi""#)
        },
        Row {
            upstream: r#""max_tokens":64000"#,
            ..ok(
                CHAT,
                format!(r#"{{"model":"{MODEL}","messages":[{USER}]}}"#),
                r#""content":"hi""#,
            )
        },
        ok(RESPONSES, responses(""), r#""status":"completed""#),
        ok(RESPONSES, responses(stream), "event: response.completed"),
        ok(
            "/backend-api/codex/responses",
            responses(stream),
            "event: response.completed",
        ),
        Row {
            upstream: r#""earlier answer""#,
            ..ok(RESPONSES, turns, "event: response.completed")
        },
    ]
}

fn refused_rows() -> Vec<Row> {
    let responses = |extra: &str| format!(r#"{{"model":"{MODEL}","max_output_tokens":5{extra},"input":"hello"}}"#);
    let unlimited = format!(r#"{{"model":"{MODEL}","messages":[{USER}]}}"#);
    let carrier = format!(
        r#"{{"model":"{MODEL}","max_output_tokens":5,"input":[{{"type":"compaction","encrypted_content":"ck.anthropic-compaction.v1.e30"}}]}}"#
    );
    let invalid = "invalid_request_error";
    vec![
        refused(CHAT, "{".into(), 400, invalid),
        refused(MESSAGES, "{".into(), 400, r#""type":"error""#),
        refused(
            &format!("/v1beta/models/{MODEL}:generateContent"),
            "{".into(),
            400,
            "INVALID_ARGUMENT",
        ),
        refused(CHAT, format!(r#"{{"model":"{MODEL}","input":"hello"}}"#), 400, invalid),
        refused(MESSAGES, unlimited, 400, invalid),
        refused(RESPONSES, "{".into(), 400, invalid),
        refused(RESPONSES, carrier, 400, invalid),
        refused(
            RESPONSES,
            responses(r#","conversation":"conv_1""#),
            400,
            r#""param":"conversation""#,
        ),
        refused(
            RESPONSES,
            responses(r#","previous_response_id":"resp_upstream""#),
            400,
            "previous_response_not_found",
        ),
        refused(
            "/v1/completions",
            format!(r#"{{"model":"{MODEL}","prompt":"hi"}}"#),
            501,
            "unsupported_endpoint",
        ),
        refused(
            "/v1beta/interactions",
            format!(r#"{{"model":"{MODEL}","input":"hi"}}"#),
            501,
            r#"{"error":{"code":"unimplemented","message":"#,
        ),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_routes_decode_before_selection() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let service = serve(&claude(&up.url, &["fake-ok"]), 100_000);
    let mut failures = Vec::new();
    for row in accepted_rows().into_iter().chain(refused_rows()) {
        up.clear();
        let got = read(post_request(&service, &row.path, &row.body).header("X-Ck-Stream-Cursor", "v1.e.0")).await;
        let sent = up.sent();
        let accepted = row.sends == 1;
        let mut wrong = got.status != row.status || !got.text.contains(row.reply) || sent.len() != row.sends;
        wrong |= accepted == got.header("x-ck-stream-id").is_empty();
        wrong |= !row.upstream.is_empty() && !sent.first().is_some_and(|s| s.body.to_string().contains(row.upstream));
        if wrong {
            let upstream = sent.first().map(|s| s.body.to_string()).unwrap_or_default();
            failures.push(format!(
                "{} {} -> {} {} upstream {}: {upstream}",
                row.path,
                row.body,
                got.status,
                got.text,
                sent.len()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Gemini action parsing and a compaction for a model without a known `max_tokens`.
#[tokio::test(flavor = "multi_thread")]
async fn par_http2_gemini_actions_and_compaction_refusals() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let service = serve(&claude(&up.url, &["fake-ok"]), 1000);
    let got = post(&service, "/v1beta/models/x", "{}").await;
    assert_eq!(got.status, 404, "{}", got.text);
    assert_eq!(got.json()["error"]["code"], 404, "{}", got.text);
    assert_eq!(got.json()["error"]["status"], "NOT_FOUND", "{}", got.text);
    let got = post(&service, &format!("/v1beta/models/{MODEL}:embed"), "{}").await;
    assert_eq!(got.status, 404, "{}", got.text);
    assert_eq!(got.json()["error"]["status"], "NOT_FOUND", "{}", got.text);
    let service = serve(&friendly(&up.url, UNLISTED, true), 1000);
    let body = r#"{"model":"team/friendly","input":"x","stream":false}"#;
    let got = post(&service, "/v1/responses/compact", body).await;
    assert_eq!(got.status, 400, "{}", got.text);
    assert!(got.text.contains("max_tokens is required"), "{}", got.text);
    assert!(up.sent().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_orphan_delegation_is_rewritten_for_every_provider() {
    let input = r#"[{"type":"function_call","call_id":"c1","name":"create_thread","namespace":"codex_app","arguments":"{}"},{"type":"function_call_output","call_id":"c1","name":"create_thread","namespace":"codex_app","output":"paired"},{"type":"function_call_output","call_id":"c1","name":"create_thread","namespace":"codex_app","output":"second <one>"}]"#;
    // The same preparation readies an official Codex client's collaboration tools.
    let tool = r#"{"type":"function","name":"send_message","parameters":{"type":"object","properties":{"message":{"type":"string","encrypted":true}}}}"#;
    let body = format!(r#"{{"model":"{MODEL}","max_output_tokens":5,"input":{input},"tools":[{tool}]}}"#);
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let setting = "client:\n  codex:\n    optimize-multi-agent-v2: true\nupstream:\n  codex:\n    orphan-delegation-compatibility: true\n";
    let service = serve(&format!("{setting}{}", claude(&up.url, &["fake-ok"])), 1000);
    let request = wreq::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("x-openai-subagent", "collab_spawn")
        .header("user-agent", "codex_cli_rs/0.1.0")
        .body(body);
    let got = read(request).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let sent = up.sent()[0].body.to_string();
    assert!(
        sent.contains("Tool output from codex_app__create_thread:\\nsecond <one>"),
        "{sent}"
    );
    assert!(sent.contains(r#""message":{"type":"string"}"#), "{sent}");
}

/// The rewrites before dispatch recurse once per level: a body past the limit is refused first.
#[tokio::test(flavor = "multi_thread")]
async fn par_http2_deep_tools_are_refused_before_the_rewrites() {
    let up = upstream(|sent, _| answer(&sent.body)).await;
    let setting = "client:\n  codex:\n    optimize-multi-agent-v2: true\n";
    let service = serve(&format!("{setting}{}", claude(&up.url, &["fake-ok"])), 1000);
    let tools = format!(
        "{}{}",
        r#"{"type":"namespace","tools":["#.repeat(100_000),
        "]}".repeat(100_000)
    );
    let request = wreq::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("user-agent", "codex_cli_rs/0.1.0")
        .body(format!(r#"{{"model":"{MODEL}","input":"x","tools":[{tools}]}}"#));
    let got = read(request).await;
    assert_eq!(got.status, 413, "{}", got.text);
    assert!(up.sent().is_empty());
}

const PATCH: &str = "*** Begin Patch\n*** End Patch";

/// A Meta stream calling the `apply_patch` function; the completion lists no output.
fn meta_patch_sse() -> String {
    let arguments = json!({"input": PATCH}).to_string();
    let call = json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call_p",
        "name":"apply_patch","arguments":arguments});
    let response = |status: &str| {
        json!({"id":"resp_up","object":"response","created_at":1,"status":status,"model":"muse-wonder-1.0",
            "output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}})
    };
    [
        json!({"type":"response.created","response":response("in_progress")}),
        json!({"type":"response.output_item.added","output_index":0,"item":call}),
        json!({"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"arguments":arguments}),
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        json!({"type":"response.completed","response":response("completed")}),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_meta_serves_apply_patch_and_its_continuation() {
    let up = upstream(|_, _| event_stream(meta_patch_sse())).await;
    let tail = format!(
        "api-keys:\n  meta:\n    - base-url: {}/v1\n      keys:\n        - api-key: fake-meta\n",
        up.url
    );
    let service = serve(&tail, 1000);
    let tool = r#"{"type":"custom","name":"apply_patch","description":"Patch","format":{"type":"grammar","syntax":"lark","definition":"start: x"}}"#;
    let body = format!(r#"{{"model":"muse-wonder-1.0","input":"patch it","tools":[{tool}]}}"#);
    let got = post(&service, "/v1/responses", &body).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let call = got.json()["output"][0].clone();
    assert_eq!(call["type"], "custom_tool_call", "{}", got.text);
    assert_eq!(call["name"], "apply_patch", "{}", got.text);
    assert_eq!(call["input"], PATCH, "{}", got.text);
    let id = got.json()["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("resp_") && id != "resp_up", "{id}");
    up.clear();

    let body = format!(
        r#"{{"model":"muse-wonder-1.0","previous_response_id":"{id}","input":[{{"type":"custom_tool_call_output","call_id":"call_p","output":"done"}}],"tools":[{tool}]}}"#
    );
    let got = post(&service, "/v1/responses", &body).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let last = up.sent().pop().unwrap();
    assert_eq!(last.key, "fake-meta");
    let sent = last.body;
    assert_eq!(sent["tools"][0]["type"], "function", "{sent}");
    let kinds: Vec<Value> = sent["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].clone())
        .collect();
    assert_eq!(kinds, ["message", "function_call", "function_call_output"], "{sent}");
    assert_eq!(sent["input"][1]["name"], "apply_patch", "{sent}");
    assert!(
        sent["input"][1]["arguments"].as_str().unwrap().contains("Begin Patch"),
        "{sent}"
    );
    assert!(sent.get("previous_response_id").is_none(), "{sent}");
}
