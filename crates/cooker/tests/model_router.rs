//! Mounted model-router regressions against a freshly imported private SQLite database.

use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

#[allow(dead_code)]
#[path = "slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "slice_chat/mock.rs"]
mod mock;
#[allow(dead_code)]
#[path = "slice_chat/service.rs"]
mod service;

use http::{Response, header, parse, post};
use mock::{Mock, Reply};
use serde_json::{Value, json};
use service::{Service, field, number, upstream_body};

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const CLIENT_KEY: &str = "demo-key";
const OTHER_KEY: &str = "other-key";
const LEGACY_KEY: &str = "legacy-key";
const UPSTREAM_KEY: &str = "sk-mock-upstream";
const WAIT: Duration = Duration::from_secs(15);

fn setup(mock: &Mock, extra: &str) -> Service {
    setup_with_judge(mock, extra, "judge", "")
}

fn setup_with_judge(mock: &Mock, extra: &str, judge: &str, judge_entries: &str) -> Service {
    let service = Service::with_config(|port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: fixture-manager}}\nupstream:\n  claude:\n    disable-cloaking-model-list: true\naccess:\n  api-keys: [{LEGACY_KEY}, {CLIENT_KEY}]\nartificial-analysis:\n  cache-file: CACHE\napi-keys:\n  openai-compatibility:\n    - name: probe-upstream\n      base-url: {}\n      models:\n        - {{name: up-cheap, alias: cheap, display-name: Cheap One}}\n        - {{name: up-top, alias: top, display-name: Top One}}\n        - {{name: up-judge, alias: judge}}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n{judge_entries}model-routers:\n  - name: smart\n    judge: {judge}\n    models: [cheap, top]\n    fallback-models: 1\n{extra}",
            mock.base_url()
        )
    });
    let row = |name, index, cost| {
        json!({"name":name,"evaluations":{"artificial_analysis_intelligence_index":index},
            "artificial_analysis_intelligence_index_cost":{"cost_per_task":{"total_cost":cost}},
            "pricing":{"price_1m_input_tokens":1,"price_1m_output_tokens":1}})
    };
    let cache = service.root.join("benchmarks.json");
    std::fs::write(
        &cache,
        json!({"fetchedAt":0,"data":[row("Cheap One",30,0.1),row("Top One",70,3.0)]}).to_string(),
    )
    .unwrap();
    let config = std::fs::read_to_string(&service.config).unwrap();
    std::fs::write(&service.config, config.replace("CACHE", &cache.display().to_string())).unwrap();
    service
}

fn import_and_restart(service: &mut Service) {
    service.start();
    let status = service.terminate();
    assert!(status.success(), "cooker child failed to stop after import: {status}");
    assert!(service.root.join("cooker.db").is_file());
    std::fs::remove_file(&service.config).unwrap();
    service.start();
}

fn chat(service: &Service, key: &str, model: &str) -> Response {
    chat_with(service, key, model, &[])
}

fn chat_with(service: &Service, key: &str, model: &str, headers: &[(&str, &str)]) -> Response {
    let body = json!({"model":model,"messages":[{"role":"user","content":"hello"}]});
    http::post_with(service.port, Some(key), headers, &body.to_string())
}

fn get(service: &Service, path: &str, extra: &str) -> Response {
    get_as(service, LEGACY_KEY, path, extra)
}

fn get_as(service: &Service, key: &str, path: &str, extra: &str) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {key}\r\n{extra}Connection: close\r\n\r\n"
    )
    .unwrap();
    let (head, body) = http::read_message(&mut stream).unwrap();
    parse(head, body)
}

fn json_body(reply: &Response) -> Value {
    serde_json::from_str(&reply.body).unwrap_or_else(|error| panic!("not JSON: {error}: {}", reply.body))
}

fn sent(mock: &Mock) -> Vec<String> {
    mock.seen()
        .iter()
        .map(|request| {
            assert_eq!(request.path, "/v1/chat/completions");
            upstream_body(request)["model"].as_str().unwrap().to_owned()
        })
        .collect()
}

fn completion(id: &str, text: &str, input: u64, output: u64) -> Reply {
    Reply::Json(
        200,
        json!({"id":id,"object":"chat.completion","created":1,
        "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input+output}})
        .to_string(),
    )
}

#[test]
fn model_router_chat_selects_the_graded_target() {
    assert_graded_chat_charge(completion("private-judge-id", "4", 3, 1));
}

#[test]
fn model_router_chat_charges_single_choice_reported_total() {
    assert_graded_chat_charge(Reply::Json(
        200,
        json!({"id":"private-judge-id","object":"chat.completion","created":1,
            "choices":[{"index":0,"message":{"role":"assistant","content":"4"},
                "finish_reason":"stop","usage":{"total_tokens":4}}]})
        .to_string(),
    ));
}

#[path = "model_router/usage.rs"]
mod usage;

#[path = "model_router/warm_up.rs"]
mod warm_up;

#[path = "model_router/judge_protocol.rs"]
mod judge_protocol;

fn assert_graded_chat_charge(judge: Reply) {
    let mock = Mock::start(vec![]);
    let mut service = setup(&mock, "");
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    for model in ["judge", "cheap", "top"] {
        let reply = chat(&service, LEGACY_KEY, model);
        assert_eq!(reply.status, 200, "direct {model}");
    }
    let direct = sent(&mock);
    assert_eq!(direct, ["up-judge", "up-cheap", "up-top"]);
    assert_eq!(service.remaining(), 100);
    let start = service.revision();
    mock.push(judge);
    let Reply::Json(_, answer) = completion("serving-id", "ok", 7, 3) else {
        unreachable!()
    };
    mock.push(Reply::HeldJson(200, answer));
    let reply = std::thread::scope(|scope| {
        let call = scope.spawn(|| chat_with(&service, CLIENT_KEY, "smart", &[("X-Ck-Stream-Cursor", "v1.b.0")]));
        // A missing outer send (the fixed-base red) must report its actual HTTP reply.
        let first = service.wait_lines("demo", 1);
        let judge_settlement = if field(&first[0], "target").is_some() {
            mock.wait_for_requests(5);
            let settlement = charge(&first[0]);
            if settlement.1 == 4 {
                service.wait_remaining(96);
            }
            Some(settlement)
        } else {
            None
        };
        mock.release();
        (call.join().unwrap(), judge_settlement)
    });
    let (reply, judge_settlement) = reply;
    let calls = sent(&mock);
    assert_eq!(reply.status, 200, "direct={direct:?}; routed={:?}", &calls[3..]);
    assert_eq!(&calls[3..], ["up-judge", "up-top"]);
    assert_eq!(
        judge_settlement,
        Some(("probe-upstream/up-judge".into(), 4, start + 1)),
        "balance after answer: {}",
        service.remaining()
    );
    assert_eq!(
        header(&reply.head, "x-ck-routed-provider").as_deref(),
        Some("probe-upstream")
    );
    assert_eq!(header(&reply.head, "x-ck-routed-model").as_deref(), Some("top"));
    let body = json_body(&reply);
    assert_eq!(body["choices"][0]["message"]["content"], "ok");
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens":7,"completion_tokens":3,"total_tokens":10})
    );
    assert!(!reply.body.contains("private-judge-id"));
    service.wait_remaining(86);
    let logs = service.wait_lines("demo", 2);
    assert_eq!(logs.len(), 2);
    assert_eq!(charge(&logs[1]), ("probe-upstream/up-top".into(), 10, start + 2));
    // The judge's call serves the same client request.
    assert!(field(&logs[0], "request_id").is_some_and(|id| !id.is_empty()));
    assert_eq!(field(&logs[0], "request_id"), field(&logs[1], "request_id"));
    replay_answer(&service, &reply);
    assert_eq!(sent(&mock), calls);
    assert_eq!(service.lines("demo"), logs);
    assert_eq!(service.revision(), start + 2);
    assert_eq!(service.remaining(), 86);
}

fn charge(line: &str) -> (String, u64, u64) {
    (
        field(line, "target").unwrap(),
        number(line, "charged"),
        number(line, "live_revision"),
    )
}

fn replay_answer(service: &Service, original: &Response) {
    let id = header(&original.head, "x-ck-stream-id").unwrap();
    let cursor = header(&original.head, "x-ck-stream-cursor").unwrap();
    let replay = || {
        let reply = get_as(
            service,
            CLIENT_KEY,
            &format!("/v1/streams?after={cursor}"),
            &format!("X-Ck-Stream-Id: {id}\r\n"),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(json_body(&reply), json_body(original));
    };
    std::thread::scope(|scope| {
        let one = scope.spawn(replay);
        let two = scope.spawn(replay);
        one.join().unwrap();
        two.join().unwrap();
    });
    replay();
}

#[test]
fn model_router_is_discoverable_without_registering_a_provider() {
    let mock = Mock::start(vec![]);
    let mut service = setup(&mock, "");
    import_and_restart(&mut service);
    for extra in ["", "Anthropic-Version: 2023-06-01\r\n"] {
        let reply = get(&service, "/v1/models", extra);
        assert_eq!(reply.status, 200);
        let body = json_body(&reply);
        let ids = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        for id in ["judge", "cheap", "top", "smart"] {
            assert!(ids.contains(&id), "missing {id} in {ids:?}");
        }
        let reply = get(&service, "/v1/models/smart", extra);
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(json_body(&reply)["id"], "smart");
        if extra.is_empty() {
            assert_eq!(json_body(&reply)["owned_by"], "cooker");
        }
    }
    let listed = json_body(&get(&service, "/v1beta/models", ""));
    let smart = json_body(&get(&service, "/v1beta/models/smart", ""));
    assert_eq!(smart["name"], "models/smart", "{smart}");
    assert!(listed["models"].as_array().unwrap().contains(&smart), "{listed}");
    let reply = get(
        &service,
        "/v1/models?limit=1&after_id=cheap",
        "Anthropic-Version: 2023-06-01\r\n",
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let body = json_body(&reply);
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert!(mock.seen().is_empty());
}

#[test]
fn model_router_and_load_balancer_may_not_share_a_name() {
    let mock = Mock::start(vec![]);
    let lb = "load-balancers:\n  - name: ' SMART '\n    targets: [probe-upstream/top]\n";
    let service = setup(&mock, lb);
    let (status, output) = service.refused_start();
    assert!(!status.success());
    assert_collision(&output);
    assert!(mock.seen().is_empty());

    // Assemble valid resources first, then introduce the collision as a resource edit.
    let distinct = setup(&mock, &lb.replace(" SMART ", "balanced"));
    let text = std::fs::read_to_string(&distinct.config).unwrap();
    let mut resources = ck_config::resources::import_yaml(&text, &[]).unwrap();
    let router = resources
        .iter_mut()
        .find(|r| r.kind == ck_config::resources::Kind::Router)
        .unwrap();
    router.spec["name"] = json!(" Balanced ");
    let err = ck_config::resources::config(&resources).unwrap_err();
    assert_collision(&err.to_string());
}

fn assert_collision(error: &str) {
    assert!(error.contains("load-balancers[0].name"), "{error}");
    assert!(error.contains("model-routers[0].name"), "{error}");
}

#[test]
fn model_router_settles_last_failed_snapshot_before_the_fallback() {
    let mock = Mock::start(vec![
        completion("private-judge-id", "4", 3, 1),
        Reply::Sse {
            events: vec![
                mock::usage_chunk(2, 1, 3),
                mock::usage_chunk(2, 1, 3),
                mock::usage_chunk(4, 2, 6),
            ],
            hold_before: None,
            truncate: true,
        },
        mock::sse(Some(10)),
    ]);
    let mut service = setup(&mock, "");
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let start = service.revision();
    let request = json!({"model":"smart","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hello"}]});
    let reply = post(service.port, Some(CLIENT_KEY), &request.to_string());
    assert_eq!(
        reply.status,
        200,
        "calls={:?}; {}\n{}",
        sent(&mock),
        reply.body,
        service.log()
    );
    assert_eq!(
        header(&reply.head, "x-ck-routed-model").as_deref(),
        Some("cheap"),
        "calls={:?}; body={}\n{}",
        sent(&mock),
        reply.body,
        service.log()
    );
    assert_eq!(sent(&mock), ["up-judge", "up-top", "up-cheap"]);
    let reports: Vec<Value> = reply
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|event| serde_json::from_str::<Value>(event).ok())
        .filter_map(|row| row.get("usage").cloned())
        .filter(|report| !report.is_null())
        .collect();
    assert_eq!(
        reports,
        [json!({"prompt_tokens":5,"completion_tokens":5,"total_tokens":10})]
    );
    let lines = service.wait_lines("demo", 3);
    assert_eq!(
        lines.iter().map(|line| charge(line)).collect::<Vec<_>>(),
        [
            ("probe-upstream/up-judge".into(), 4, start + 1),
            ("probe-upstream/up-top".into(), 6, start + 2),
            ("probe-upstream/up-cheap".into(), 10, start + 3),
        ]
    );
    assert_eq!(field(&lines[1], "request_id"), field(&lines[2], "request_id"));
    service.wait_remaining(80);
}

#[test]
fn model_router_ranks_the_first_live_load_balancer_tier_and_retries_inside_it() {
    let judge = Mock::start(vec![
        completion("judge-one", "4", 3, 1),
        completion("judge-two", "4", 3, 1),
    ]);
    let global_excluded = Mock::start(vec![]);
    let router_excluded = Mock::start(vec![]);
    let early = Mock::start(vec![
        completion("early", "first tier", 7, 3),
        Reply::HeldJson(500, r#"{"error":{"message":"temporary","type":"server_error"}}"#.into()),
    ]);
    let late = Mock::start(vec![completion("late", "later tier", 7, 3)]);
    let tiers = [
        (&global_excluded, "global-blocked"),
        (&router_excluded, "router-blocked"),
        (&early, "early"),
        (&late, "late"),
    ];
    let extra = "routing:\n  providers:\n    exclude: [global-blocked]\nload-balancers:\n  - name: bundle\n    targets: [global-blocked/g, router-blocked/r, early/e, late/l]\n";
    let mut service = setup(&judge, extra);
    let text = std::fs::read_to_string(&service.config).unwrap();
    let (prefix, rest) = text.split_once("model-routers:").unwrap();
    let mut config = prefix.to_owned();
    use std::fmt::Write;
    for ((mock, provider), alias) in tiers.into_iter().zip(["g", "r", "e", "l"]) {
        writeln!(config, "    - name: {provider}\n      base-url: {}\n      models: [{{name: up-{provider}, alias: {alias}, display-name: Top One}}]\n      keys: [{{api-key: sk-synthetic-{provider}}}]", mock.base_url()).unwrap();
    }
    config.push_str("model-routers:");
    config.push_str(&rest.replace(
        "models: [cheap, top]",
        "models: [cheap, bundle]\n    providers: {exclude: [router-blocked], order: [late, early]}",
    ));
    std::fs::write(&service.config, config).unwrap();
    import_and_restart(&mut service);
    let first = chat(&service, LEGACY_KEY, "smart");
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(header(&first.head, "x-ck-routed-provider").as_deref(), Some("early"));
    assert_eq!(header(&first.head, "x-ck-routed-model").as_deref(), Some("bundle"));
    assert_eq!(sent(&early), ["up-early"]);
    let second = std::thread::scope(|scope| {
        let call = scope.spawn(|| chat(&service, LEGACY_KEY, "smart"));
        early.wait_for_requests(2);
        assert!(late.seen().is_empty());
        early.release();
        call.join().unwrap()
    });
    assert_eq!(second.status, 200, "{}", second.body);
    assert_eq!(header(&second.head, "x-ck-routed-provider").as_deref(), Some("late"));
    assert_eq!(header(&second.head, "x-ck-routed-model").as_deref(), Some("bundle"));
    assert_eq!(sent(&early), ["up-early", "up-early"]);
    assert_eq!(sent(&late), ["up-late"]);
    assert_eq!(sent(&judge), ["up-judge", "up-judge"]);
    assert!(global_excluded.seen().is_empty());
    assert!(router_excluded.seen().is_empty());
}

#[test]
fn model_router_rejects_schema_at_the_actual_alias_without_a_send() {
    let mock = Mock::start(vec![
        completion("judge", "4", 3, 1),
        Reply::Json(500, r#"{"error":{"message":"retry"}}"#.into()),
        completion("cheap", "ok", 7, 3),
    ]);
    let mut service = setup(&mock, "routing:\n  strategy: fill-first\n");
    let config = std::fs::read_to_string(&service.config).unwrap().replace(
        "{name: up-cheap, alias: cheap, display-name: Cheap One}",
        "{name: glm-5.3, alias: cheap, display-name: Cheap One, thinking: {levels: [low]}}\n        - {name: up-cheap, alias: cheap, display-name: Cheap One, thinking: {levels: [low]}}",
    ).replace("{name: up-top, alias: top, display-name: Top One}", "{name: up-top, alias: top, display-name: Top One, thinking: {levels: [high]}}");
    std::fs::write(&service.config, config).unwrap();
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let request = json!({"model":"smart","reasoning_effort":"xhigh","messages":[{"role":"user","content":"hi"}],"response_format":{
        "type":"json_schema","json_schema":{"name":"test","strict":true,"schema":{"type":"object","properties":{},"additionalProperties":false}}}});
    let reply = post(service.port, Some(CLIENT_KEY), &request.to_string());
    assert_eq!(
        reply.status,
        200,
        "calls={:?}; {}\n{}",
        sent(&mock),
        reply.body,
        service.log()
    );
    assert_eq!(sent(&mock), ["up-judge", "up-top", "up-cheap"]);
    for (sent, effort) in mock.seen().iter().skip(1).zip(["high", "low"]) {
        assert_eq!(upstream_body(sent)["reasoning_effort"], effort);
    }
    service.wait_remaining(86);
}

#[test]
fn model_router_owner_cancel_stops_the_private_exchange_before_any_outer_send() {
    let Reply::Json(_, grade) = completion("judge", "4", 3, 1) else {
        unreachable!()
    };
    let mock = Mock::start(vec![Reply::HeldJson(200, grade)]);
    let mut service = setup(&mock, "");
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let revision = service.revision();
    let queued = http::post_to(
        service.port,
        "/v1/responses",
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"smart","input":"held router","background":true}"#,
    );
    assert_eq!(queued.status, 200, "{}", queued.body);
    let queued = json_body(&queued);
    assert_eq!(queued["status"], "queued");
    let id = queued["id"].as_str().unwrap();
    mock.wait_for_requests(1);
    let cancelled = http::post_to(
        service.port,
        &format!("/v1/responses/{id}/cancel"),
        Some(CLIENT_KEY),
        &[],
        "",
    );
    assert_eq!(cancelled.status, 200, "{}", cancelled.body);
    assert_eq!(json_body(&cancelled)["status"], "cancelled");
    // This cannot be satisfied by waiting for the private judge's ten-second deadline.
    let lines = service.wait_lines_within("demo", 1, Duration::from_secs(4));
    let attempts: Vec<_> = lines.iter().filter(|line| field(line, "target").is_some()).collect();
    assert_eq!(attempts.len(), 1, "{lines:?}");
    assert_eq!(field(attempts[0], "usage").as_deref(), Some("unreported"));
    assert_eq!(charge(attempts[0]), ("probe-upstream/up-judge".into(), 0, revision));
    mock.release();
    assert!(service.terminate().success(), "{}", service.log());
    assert_eq!(sent(&mock), ["up-judge"]);
    let final_attempts: Vec<_> = service
        .lines("demo")
        .into_iter()
        .filter(|line| field(line, "target").is_some())
        .collect();
    assert_eq!(final_attempts, [attempts[0].clone()]);
    assert_eq!(service.saved_remaining(), 100);
    assert_eq!(service.revision(), revision);
}

#[test]
fn model_router_unavailable_grade_does_not_supply_phantom_usage() {
    let grade = |text| {
        json!({"id":"judge","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}]}).to_string()
    };
    for grade in [grade("no digit"), grade("4") + &" ".repeat(1 << 20)] {
        let partial = json!({"id":"answer","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2}});
        let mock = Mock::start(vec![Reply::Json(200, grade), Reply::Json(200, partial.to_string())]);
        let mut service = setup(&mock, "");
        service.limit(CLIENT_KEY, 100);
        import_and_restart(&mut service);
        let revision = service.revision();
        let reply = chat(&service, CLIENT_KEY, "smart");
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(sent(&mock), ["up-judge", "up-cheap"]);
        assert_eq!(json_body(&reply)["usage"], json!({"prompt_tokens":2}));
        let lines = service.wait_lines("demo", 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(field(&lines[0], "usage").as_deref(), Some("unreported"));
        assert_eq!(charge(&lines[0]), ("probe-upstream/up-judge".into(), 0, revision));
        assert_eq!(charge(&lines[1]), ("probe-upstream/up-cheap".into(), 2, revision + 1));
        service.wait_remaining(98);
    }
}

#[test]
fn model_router_keeps_a_stronger_conversation_model_and_does_not_judge_tools() {
    let mock = Mock::start(vec![
        completion("judge-one", "4", 3, 1),
        completion("turn-one", "top", 7, 3),
        completion("judge-two", "0", 3, 1),
        completion("turn-two", "still top", 7, 3),
        completion("turn-three", "tool completed", 7, 3),
    ]);
    let mut service = setup(&mock, "");
    import_and_restart(&mut service);
    let first = json!([{"role":"user","content":"first"}]);
    let second = json!([{"role":"user","content":"second"}]);
    let tool = json!([
        {"role":"user","content":"second"},
        {"role":"assistant","tool_calls":[{"id":"call_test","type":"function","function":{"name":"probe","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"call_test","content":"result"},
    ]);
    for (messages, text) in [(first, "top"), (second, "still top"), (tool, "tool completed")] {
        let body = json!({"model":"smart","messages":messages});
        let reply = http::post_with(
            service.port,
            Some(LEGACY_KEY),
            &[("X-Session-Id", "router-session")],
            &body.to_string(),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(header(&reply.head, "x-ck-routed-model").as_deref(), Some("top"));
        assert_eq!(json_body(&reply)["choices"][0]["message"]["content"], text);
    }
    assert_eq!(sent(&mock), ["up-judge", "up-top", "up-judge", "up-top", "up-top"]);
}

#[path = "model_router/admission.rs"]
mod admission;
#[path = "model_router/grade.rs"]
mod grade;

#[test]
fn model_router_does_not_spend_a_move_after_only_local_refusals() {
    let mock = Mock::start(vec![]);
    let mut service = setup(&mock, "");
    let config = std::fs::read_to_string(&service.config)
        .unwrap()
        .replace(
            "{name: up-top, alias: top, display-name: Top One}",
            "{name: glm-5.3, alias: top}\n        - {name: glm-5.3-flash, alias: top}",
        )
        .replace("models: [cheap, top]", "models: [top, cheap]");
    std::fs::write(&service.config, config).unwrap();
    std::fs::remove_file(service.root.join("benchmarks.json")).unwrap();
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let revision = service.revision();
    let request = json!({"model":"smart","messages":[{"role":"user","content":"hi"}],"response_format":{
        "type":"json_schema","json_schema":{"name":"test","strict":true,"schema":{"type":"object","properties":{},"additionalProperties":false}}}});
    let reply = post(service.port, Some(CLIENT_KEY), &request.to_string());
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert!(reply.body.contains("destination"), "{}", reply.body);
    assert!(mock.seen().is_empty());
    assert!(service.lines("demo").iter().all(|line| field(line, "target").is_none()));
    assert_eq!(service.remaining(), 100);
    assert_eq!(service.revision(), revision);
}
