// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/claude/tests.rs
use super::*;
use crate::exec::Caller;
use ck_config::gostr::GoStr;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

mod compaction;
mod history;
mod messages;
mod observability;
mod rate_limits;
mod replay;
mod scenarios;
mod tool_search;

thread_local! {
    /// The clock requests prepared on this test thread read, when set.
    static CLOCK: std::cell::Cell<Option<chrono::DateTime<chrono::Utc>>> = const { std::cell::Cell::new(None) };
    /// The date the currentDate reminder reads on this test thread, when pinned.
    static TODAY: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The instant [`set_clock`] set for this thread.
pub(super) fn clock() -> Option<chrono::DateTime<chrono::Utc>> {
    CLOCK.get()
}

/// Sets the clock requests prepared on this thread read, as Go's tests do with
/// `claudeCodeCurrentTimeFunc`, until a [`Pins`] guard drops. `#[tokio::test]` runs the
/// executor on the test's own thread.
fn set_clock(now: Option<&str>) {
    CLOCK.set(now.map(|now| chrono::DateTime::parse_from_rfc3339(now).unwrap().to_utc()));
}

/// The local date [`pin_today`] pinned for this thread.
pub(super) fn pinned_today() -> Option<String> {
    TODAY.with_borrow(Clone::clone)
}

/// Pins the date itself, for replays of a Go run that recorded only the date its clock
/// gave in the credential's zone, until the returned guard drops.
pub(super) fn pin_today(date: Option<&str>) -> Pins {
    TODAY.with_borrow_mut(|today| *today = date.map(str::to_owned));
    Pins
}

/// Releases this thread's clock and date pins when it drops, so a test that panics
/// leaves neither behind.
pub(super) struct Pins;

impl Drop for Pins {
    fn drop(&mut self) {
        CLOCK.set(None);
        TODAY.with_borrow_mut(|today| *today = None);
    }
}

/// The harness credential (harness/fixtures.py): fake, local-only.
fn harness_credential() -> Credential {
    let metadata = serde_json::json!({
        "type": "claude", "access_token": "sk-ant-oat01-FAKE-LOCAL-ONLY",
        "refresh_token": "sk-ant-ort01-FAKE-LOCAL-ONLY", "id_token": "",
        "email": "local-fixture@example.invalid", "account_uuid": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "organization_uuid": "12345678-1234-4234-8234-123456789abc", "organization_name": "Local fixture",
        "claude_device_ids": ["0123456789abcdef".repeat(4)],
        "expired": "2099-01-01T00:00:00Z", "last_refresh": "2026-10-01T00:00:00Z",
    });
    Credential::from_file(
        Path::new("/auth"),
        Path::new("/auth/fixture.json"),
        metadata.as_object().unwrap().clone(),
    )
    .unwrap()
}

/// Go's conductor observes the quota headers of every Messages response (success,
/// undecodable success or upstream error) for Claude credentials; count_tokens results
/// skip observation.
#[tokio::test]
async fn messages_responses_record_the_quota_snapshot() {
    use axum::response::IntoResponse;
    let replies = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
        (200u16, "allowed"),
        (429, "rejected"),
        (200, "undecodable"),
        (200, "count-must-not-observe"),
    ])));
    let router = axum::Router::new().fallback(move || {
        let replies = replies.clone();
        async move {
            let (status, value) = replies.lock().unwrap().pop_front().unwrap();
            let body = if status == 200 {
                r#"{"id":"msg_q","type":"message","role":"assistant","model":"m","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1},"input_tokens":3}"#
            } else {
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"limited"}}"#
            };
            // A 2xx whose gzip body cannot be decoded still observes the headers.
            let encoding = if value == "undecodable" { "gzip" } else { "identity" };
            (
                http::StatusCode::from_u16(status).unwrap(),
                [
                    ("content-type", "application/json"),
                    ("content-encoding", encoding),
                    ("anthropic-ratelimit-unified-status", value),
                    ("anthropic-workspace-id", "ws-not-a-signal"),
                ],
                body,
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/claude.json"),
        serde_json::json!({"type":"claude"}).as_object().unwrap().clone(),
    )
    .unwrap();
    credential
        .attributes
        .insert("api_key".into(), "fake-gateway-key".into());
    credential.attributes.insert("base_url".into(), base);
    let request = |operation| {
        let body = Bytes::from_static(br#"{"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#);
        ExecRequest {
            operation,
            source_format: Format::Claude,
            response_format: Format::Claude,
            requested_model: "m".into(),
            model: "m".into(),
            original_body: body.clone(),
            body,
            stream: false,
            alt: None,
            session: None,
            execution_session: None,
            derived_session: None,
            resolved_model: None,
            usage: Default::default(),
            request_path: String::new(),
            headers: Default::default(),
            caller: Caller {
                principal: "fake-client".into(),
                source: "x-api-key",
                provider: String::new(),
            },
        }
    };
    let cfg = Config::parse("").unwrap();
    let signal = |executor: &ClaudeExecutor| {
        let snapshot = executor.quota().snapshot(&credential.id).unwrap();
        assert_eq!(snapshot.signals.len(), 1, "only quota headers are signals");
        snapshot.signals["Anthropic-Ratelimit-Unified-Status"].clone()
    };
    assert!(executor.quota().snapshot(&credential.id).is_none());
    executor
        .execute(&credential, request(Operation::Generate), &cfg)
        .await
        .unwrap();
    assert_eq!(signal(&executor), "allowed");
    // Go also observes the result model's state (`model_quotas`).
    assert_eq!(
        executor.quota().model_snapshots(&credential.id).get("m"),
        executor.quota().snapshot(&credential.id).as_ref()
    );
    let error = executor
        .execute(&credential, request(Operation::Generate), &cfg)
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, 429);
    assert_eq!(signal(&executor), "rejected");
    assert!(
        executor
            .execute(&credential, request(Operation::Generate), &cfg)
            .await
            .is_err()
    );
    assert_eq!(signal(&executor), "undecodable");
    // A custom origin counts locally; Delegation's upstream count still never observes.
    let count = Delegation {
        count_upstream: true,
        ..Default::default()
    };
    executor
        .execute_delegated(&credential, request(Operation::CountTokens), &cfg, count)
        .await
        .unwrap();
    assert_eq!(signal(&executor), "undecodable");
}

/// Go `session.Enrich` + `ExtractSessionID`, as the server applies them before the
/// executor (crates/ck-server/src/scheduling/session.rs, on the shared `crate::session`).
fn enrich(mut req: ExecRequest) -> ExecRequest {
    use crate::session::{self as shared, Meta};
    let scope = shared::caller_scope(&req.caller.principal);
    req.derived_session = shared::derived_id(
        req.source_format,
        &req.headers,
        &req.original_body,
        req.execution_session.as_deref(),
        &scope,
    );
    let meta = Meta {
        execution_session: req.execution_session.as_deref(),
        derived: req.derived_session.as_deref(),
    };
    let id = shared::extract_session_id(&req.headers, &req.original_body, &meta);
    req.session = (!id.is_empty()).then(|| shared::bound_session_identity(&id));
    req
}

/// Replaces values Go and Rust generate independently (random device/session IDs in
/// non-CLI fake user IDs, and the CCH computed over them) with fixed markers.
fn normalize_random(text: &str) -> String {
    let device = regex::Regex::new(r#"(device_id\\?":\\?")[0-9a-f]{64}"#).unwrap();
    let session = regex::Regex::new(r#"(session_id\\?":\\?")[0-9a-f-]{36}"#).unwrap();
    let cch = regex::Regex::new(r"cch=[0-9a-f]{5};").unwrap();
    let text = device.replace_all(text, "${1}<device>");
    let text = session.replace_all(&text, "${1}<session>");
    cch.replace_all(&text, "cch=<cch>;").into_owned()
}

/// The model capabilities Go bound to the scenario's request (dispatch's job in Rust).
fn resolved(scenario: &Value) -> Option<crate::exec::ResolvedModel> {
    let info = scenario.get("resolved_info")?.as_object()?.clone();
    Some(crate::exec::ResolvedModel {
        info: crate::registry::ModelInfo::from_raw(info).unwrap(),
        source: crate::exec::ResolvedSource::ApiKey,
    })
}

/// Go v8.0.27's upstream body with the caller system blocks it left top-level (those
/// after the billing, Claude Code identity and Fable blocks) moved into one system
/// turn each after the leading user run (the first user turn and the user turns and
/// effort directives that follow it), where cooker puts them for API keys too.
/// Every other byte is Go's; a body without such blocks comes back unchanged.
pub(super) fn with_relocated_system(go_body: &str) -> String {
    let system = rawjson::get(go_body, "system");
    let blocks = system.array();
    let ours = |block: &rawjson::Value| {
        let text = block.get("text");
        let text = text.str();
        text.starts_with(cloak::BILLING_PREFIX) || text == cloak::CLI_IDENTITY || text == cloak::FABLE_REPORTING
    };
    let kept = blocks.iter().take_while(|b| ours(b)).count();
    if kept == blocks.len() {
        return go_body.to_owned();
    }
    let messages = rawjson::get(go_body, "messages");
    let messages = messages.array();
    let role = |i: usize| messages[i].get("role").str().to_owned();
    let first = (0..messages.len()).find(|&i| role(i) == "user").expect("a user turn");
    let mut at = first + 1;
    while at < messages.len()
        && (role(at) == "user" || (role(at) == "system" && messages[at].get("output_config").exists()))
    {
        at += 1;
    }
    let turns: Vec<String> = blocks[kept..]
        .iter()
        .map(|b| format!(r#"{{"role":"system","content":[{}]}}"#, b.json()))
        .collect();
    let list: Vec<&str> = messages[..at]
        .iter()
        .map(|m| m.json())
        .chain(turns.iter().map(String::as_str))
        .chain(messages[at..].iter().map(|m| m.json()))
        .collect();
    let body = rawjson::set_raw(go_body, "messages", &format!("[{}]", list.join(",")));
    if kept == 0 {
        return rawjson::delete(&body, "system");
    }
    let cpa: Vec<&str> = blocks[..kept].iter().map(|b| b.json()).collect();
    rawjson::set_raw(&body, "system", &format!("[{}]", cpa.join(",")))
}

/// A loopback Messages upstream that keeps the body of every request it gets and
/// answers each with a minimal completed message, streamed when the request asks for
/// a stream. Message IDs count the requests.
async fn recording_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::response::IntoResponse;
    let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = sent.clone();
    let router = axum::Router::new().fallback(move |body: String| {
        let seen = seen.clone();
        async move {
            let stream = rawjson::get(&body, "stream").bool();
            let id = format!("msg_recorded_{}", {
                let mut seen = seen.lock().unwrap();
                seen.push(body);
                seen.len()
            });
            let message = serde_json::json!({"id": id, "type": "message", "role": "assistant",
                "model": "claude-opus-5-5", "content": [], "usage": {"input_tokens": 3, "output_tokens": 0}});
            if !stream {
                return ([(http::header::CONTENT_TYPE, "application/json")], message.to_string()).into_response();
            }
            let events = [
                serde_json::json!({"type": "message_start", "message": message}),
                serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
                serde_json::json!({"type": "message_stop"}),
            ];
            let sse: String = events
                .iter()
                .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                .collect();
            ([(http::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, sent)
}

/// A native Messages request from a coding client, with the session the server
/// derives for it.
fn client_request(body: String, headers: http::HeaderMap) -> ExecRequest {
    let model = rawjson::string(&body, "model");
    let stream = rawjson::get(&body, "stream").bool();
    let body = Bytes::from(body);
    enrich(ExecRequest {
        operation: Operation::Generate,
        source_format: Format::Claude,
        response_format: Format::Claude,
        requested_model: model.clone(),
        model,
        original_body: body.clone(),
        body,
        stream,
        alt: None,
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: Default::default(),
        request_path: String::new(),
        headers,
        caller: Caller {
            principal: "agent-client-key".into(),
            source: "authorization",
            provider: String::new(),
        },
    })
}

/// Sends `req` and reads the whole answer, so the turn is committed.
async fn drain(executor: &ClaudeExecutor, credential: &Credential, cfg: &Config, req: ExecRequest) {
    let response = executor.execute(credential, req, cfg).await.unwrap();
    if let ResponseBody::Stream(mut events) = response.body {
        while let Some(event) = events.next().await {
            event.unwrap();
        }
    }
}

/// The date in the currentDate reminder of the first user message.
fn reminder_date(body: &str) -> String {
    let reminder = rawjson::string(body, "messages.0.content.0.text");
    reminder.split("Today's date is ").nth(1).unwrap()[..10].to_owned()
}

/// A coding client streams one long cloaked conversation through a Claude OAuth
/// login. What Anthropic's prompt cache keys on stays byte for byte the same:
///
/// - warm: the next turn repeats the previous request's prefix;
/// - changed context: an edited caller system prompt changes the request only from
///   the turn it is moved to, after the first user message;
/// - idle: a turn 45 minutes later, past local midnight, repeats the prefix too, and
///   every breakpoint has the 1-hour TTL that outlives the gap. The currentDate
///   reminder sits in the first user message; it keeps the session's first date (Go
///   v8.0.27, 6d57ac9), and only a new conversation starts on the new date.
#[tokio::test]
async fn cloaked_conversation_prefix_holds_for_warm_changed_and_idle_turns() {
    let (base, sent) = recording_upstream().await;
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = harness_credential();
    credential.id = "midnight.json".into();
    credential.attributes.insert("base_url".into(), base);
    credential.attributes.insert("timezone".into(), "UTC".into());
    let cfg = Config::parse("").unwrap();
    let tools = r#"[{"name":"Read","description":"Read a file","input_schema":{"type":"object"}}]"#;
    let system = r#"[{"type":"text","text":"You are a coding agent. Project rules: keep diffs small."}]"#;
    let first = r#"{"role":"user","content":[{"type":"text","text":"Port the cache fixes, then report."}]}"#;
    let edited =
        r#"[{"type":"text","text":"You are a coding agent. Project rules: keep diffs small. Run the tests."}]"#;
    let request = |system: &str, messages: &str| {
        format!(
            r#"{{"model":"claude-opus-5-5","max_tokens":64,"stream":true,"system":{system},"tools":{tools},"messages":[{messages}]}}"#
        )
    };
    let turn = |messages: &str| request(system, messages);
    let send = |body: String| client_request(body, Default::default());
    let run = |req: ExecRequest| drain(&executor, &credential, &cfg, req);
    let turn_two = format!(
        r#"{first},{{"role":"assistant","content":[{{"type":"text","text":"Done with the first half."}}]}},{{"role":"user","content":[{{"type":"text","text":"Now the second half."}}]}}"#
    );
    let turn_three = format!(
        r#"{turn_two},{{"role":"assistant","content":[{{"type":"text","text":"Second half done."}}]}},{{"role":"user","content":[{{"type":"text","text":"Report."}}]}}"#
    );
    let _pins = Pins;
    set_clock(Some("2026-10-13T23:59:30Z"));
    run(send(turn(first))).await;
    set_clock(Some("2026-10-13T23:59:40Z"));
    run(send(turn(&turn_two))).await;
    set_clock(Some("2026-10-13T23:59:50Z"));
    run(send(request(edited, &turn_two))).await;
    set_clock(Some("2026-10-14T00:45:00Z"));
    run(send(turn(&turn_three))).await;
    let fresh = r#"{"role":"user","content":[{"type":"text","text":"A new conversation."}]}"#;
    run(send(turn(fresh))).await;

    let sent = sent.lock().unwrap();
    let [cold, warm, changed, idle, fresh] = &sent[..] else {
        panic!("{} requests", sent.len());
    };
    assert_eq!(
        [cold, warm, changed, idle, fresh].map(|b| reminder_date(b)),
        ["2026-10-13", "2026-10-13", "2026-10-13", "2026-10-13", "2026-10-14"]
    );
    // The selected content the cache is keyed on, in Anthropic's order (tools, system,
    // messages), up to and including message `upto`. The billing block (system.0)
    // carries a per-request signature, as in native Claude Code; that Anthropic leaves
    // it out of the key is an upstream assumption, which bench/claude-cache-live.sh
    // confirms with real cache reads. The rolling breakpoint on the last message moves
    // on with each turn, so markers after the first two messages are left out here and
    // checked by path below.
    const ROLLING: &str = r#","cache_control":{"type":"ephemeral","ttl":"1h"}"#;
    let prefix = |body: &str, upto: usize| {
        assert!(rawjson::string(body, "system.0.text").starts_with(cloak::BILLING_PREFIX));
        let mut out = rawjson::get(body, "tools").json().to_owned();
        for block in rawjson::get(body, "system").array().iter().skip(1) {
            out.push_str(block.json());
        }
        let messages = rawjson::get(body, "messages");
        for (i, message) in messages.array().iter().enumerate().take(upto + 1) {
            out.push_str(&if i < 2 {
                message.json().to_owned()
            } else {
                message.json().replace(ROLLING, "")
            });
        }
        out
    };
    let messages = |body: &str| rawjson::get(body, "messages").array().len();
    // Warm: the whole cold request (first user message, then the caller's system turn).
    assert_eq!(messages(cold), 2);
    assert_eq!(prefix(warm, 1), prefix(cold, 1));
    // Changed context: equal through the first user message, different from the
    // relocated system turn on.
    assert_eq!(prefix(changed, 0), prefix(warm, 0));
    assert_ne!(prefix(changed, 1), prefix(warm, 1));
    // Idle: the whole warm request, past midnight.
    assert_eq!(messages(warm), 4);
    assert_eq!(prefix(idle, 3), prefix(warm, 3));
    // The breakpoints: the Claude Code identity block, the first user text, the caller
    // prompt's turn and the rolling last turn, each in the 1-hour pool (an OAuth login
    // selects it, as native Claude Code does), so none lapses after 5 minutes.
    let breakpoints = |body: &str| -> Vec<String> {
        signals::blocks(body)
            .into_iter()
            .filter(|(_, block)| rawjson::get(block, "cache_control").exists())
            .map(|(path, block)| {
                assert_eq!(
                    rawjson::get(&block, "cache_control").json(),
                    r#"{"type":"ephemeral","ttl":"1h"}"#,
                    "{path}"
                );
                path
            })
            .collect()
    };
    let fixed = ["system.1", "messages.0.content.1", "messages.1.content.0"];
    let with = |last: &'static str| [&fixed[..], &[last]].concat();
    assert_eq!(breakpoints(cold), fixed);
    assert_eq!(breakpoints(warm), with("messages.3.content.0"));
    assert_eq!(breakpoints(changed), with("messages.3.content.0"));
    assert_eq!(breakpoints(idle), with("messages.5.content.0"));
    assert_eq!(breakpoints(fresh), fixed);
}

/// Owned copies of the capture events an executor records.
#[derive(Default)]
pub(super) struct Captured(pub std::sync::Mutex<Vec<String>>);

impl crate::exec::CaptureObserver for Captured {
    fn record(&self, event: crate::exec::CaptureEvent<'_>) {
        use crate::exec::CaptureEvent::*;
        let line = match event {
            Request(r) => {
                let names: Vec<&str> = r.headers.iter().map(|(k, _)| k.as_str()).collect();
                format!(
                    "request {} {} provider={} id={} label={} type={} value={} body={} headers={}",
                    r.method,
                    r.url.split_once("//").unwrap().1.split_once('/').unwrap().1,
                    r.provider,
                    r.auth_id,
                    r.auth_label,
                    r.auth_type,
                    r.auth_value,
                    !r.body.is_empty(),
                    names.join(","),
                )
            }
            ResponseMetadata(status, headers) => {
                let names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
                format!("metadata {status} {}", names.join(","))
            }
            ResponseChunk(chunk) => format!("chunk {}", String::from_utf8_lossy(chunk)),
            ResponseError(error) => format!("error {error}"),
            _ => "websocket".into(),
        };
        self.0.lock().unwrap().push(line);
    }
}

/// Records what the executor reports to the usage queue.
#[derive(Default)]
pub(super) struct Usage(pub std::sync::Mutex<Vec<(&'static str, Format, String)>>);

impl crate::exec::UsageObserver for Usage {
    fn response_body(&self, format: Format, body: &[u8]) {
        let body = String::from_utf8_lossy(body).into_owned();
        self.0.lock().unwrap().push(("body", format, body));
    }
    fn response_line(&self, format: Format, line: &[u8]) {
        let line = String::from_utf8_lossy(line).into_owned();
        self.0.lock().unwrap().push(("line", format, line));
    }
    fn request(&self, format: Format, payload: &[u8]) {
        let payload = String::from_utf8_lossy(payload).into_owned();
        self.0.lock().unwrap().push(("request", format, payload));
    }
    fn upstream_model(&self, model: &str) {
        self.push("upstream_model", model);
    }
    fn round_trip_started(&self) {
        self.push("round_trip_started", "");
    }
    fn first_byte(&self) {
        self.push("first_byte", "");
    }
    fn publish(&self) {
        self.push("publish", "");
    }
    fn publish_failure(&self, status: u16, body: &str) {
        self.push("publish_failure", &format!("{status} {body}"));
    }
    fn usage_required(&self) {
        self.push("usage_required", "");
    }
    fn discard(&self) {
        self.push("discard", "");
    }
}

impl Usage {
    fn push(&self, kind: &'static str, value: &str) {
        self.0.lock().unwrap().push((kind, Format::Claude, value.to_owned()));
    }

    fn kinds(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().iter().map(|(kind, _, _)| *kind).collect()
    }
}

pub(super) fn api_key_identity(ctx: &Ctx<'_>, req: &ExecRequest, count: bool) -> bool {
    let detection = detect::detect(&req.headers, &utf8(&req.original_body), count, &ctx.settings);
    !ctx.bearer && !ctx.cli_profile && !detection.confirmed && !ctx.wire_policy(detection.confirmed).0
}
