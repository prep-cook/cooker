use super::*;
use crate::inference::model_router;
use stream_upstream::{Reply, StreamUpstream};

const SCORE: &str = r#"{"answers":{"difficulty":{"score":0.4}}}"#;

type Service = (
    Arc<Runtime>,
    std::net::SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
);

fn posts(upstream: &StreamUpstream) -> Vec<(String, String, String)> {
    upstream
        .captured()
        .iter()
        .map(|request| (request.method.clone(), request.path.clone(), wire_model(request)))
        .collect()
}

fn assert_target(response: &str, answer: &StreamUpstream, model: &str) {
    assert!(response.starts_with("HTTP/1.1 200 "), "answer did not serve");
    assert!(
        response.contains(&format!("x-ck-routed-model: {model}")),
        "answer picked a different target"
    );
    assert_eq!(answer.requests(), 1);
    let captured = answer.captured();
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert_eq!(wire_model(&captured[0]), format!("up-{model}"));
}

// A native Claude API-key judge: `openai_compat` never matches it, so the registry's
// non-compat execution lookup is the one under test. Claude appends `/v1/messages` to
// the bare base URL, while System One posts to `<base>/systemone`.
async fn claude_jev_service(answer: &StreamUpstream, judge_url: &str, judge: &str, entry: &str) -> Service {
    let cache = std::env::temp_dir().join(format!("ck-jev-claude-{}.json", uuid::Uuid::new_v4().simple()));
    let rows = [("cheap", 30, 0.1), ("mid", 40, 0.5), ("top", 70, 3.0)].map(|(name, index, cost)| {
        serde_json::json!({"name":name,"evaluations":{"artificial_analysis_intelligence_index":index},
            "artificial_analysis_intelligence_index_cost":{"cost_per_task":{"total_cost":cost}}})
    });
    std::fs::write(&cache, serde_json::json!({"fetchedAt":0,"data":rows}).to_string()).unwrap();
    // `default-max-tokens` is what a real operator needs for any custom Claude wire name:
    // without it the executor refuses every max_tokens-less body locally, judge or not.
    let config = format!(
        "artificial-analysis: {{cache-file: '{}'}}\nmodel-catalog:\n  - {{match: '**', overrides: {{default-max-tokens: 1024}}}}\napi-keys:\n  openai-compatibility:\n    - name: answer\n      base-url: {}/v1\n      models: [{{name: up-cheap, alias: cheap}}, {{name: up-mid, alias: mid}}, {{name: up-top, alias: top}}]\n      keys: [{{api-key: synthetic-answer}}]\n  claude:\n    - base-url: {}\n      {}\n      keys: [{{api-key: synthetic-native}}]\nmodel-routers:\n  - {{name: smart, judge: '{}', models: [cheap, mid, top]}}\n",
        cache.display(),
        answer.url(),
        judge_url,
        entry,
        judge
    );
    let service = serving(&config).await;
    model_router::settings(service.0.control.view().config());
    std::fs::remove_file(cache).unwrap();
    service
}

fn system_one_body(request: &stream_upstream::Captured, model: &str) {
    assert_eq!(&*request.method, "POST");
    assert!(request.header("authorization") == Some("Bearer synthetic-native"));
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], model);
    assert!(
        body["questions"]["difficulty"]["instructions"]
            .as_str()
            .unwrap()
            .contains("depth of reasoning")
    );
}

// Two distinct public aliases collide on the wire name: `grade` resolves to the native
// `jev-wire`, while the public alias `jev-wire` itself resolves to `ordinary-wire`. The
// requested registration resolves exactly to the wire being sent, so the sole judge must
// use one System One exchange rather than a metered private Chat request.
#[tokio::test]
async fn system_one_non_compat_alias_collision_uses_the_registered_native_wire() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = claude_jev_service(
        &answer,
        &judge.url(),
        "grade",
        "models: [{name: jev-wire, alias: grade}, {name: ordinary-wire, alias: jev-wire}]",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    let trace = posts(&judge);
    assert_eq!(
        trace,
        [("POST".into(), "/systemone".into(), "jev-wire".into())],
        "the collision judge did not use exactly one native System One exchange"
    );
    system_one_body(&judge.captured()[0], "jev-wire");
    assert_target(&response, &answer, "mid");
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_non_compat_selects_the_explicit_qualified_alias() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = claude_jev_service(
        &answer,
        &judge.url(),
        "grade(high)",
        "models: [{name: ordinary-wire, alias: grade}, {name: jev-wire, alias: 'grade(high)'}, {name: jev-wire}]",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    assert_eq!(
        posts(&judge),
        [("POST".into(), "/systemone".into(), "jev-wire(high)".into())],
    );
    system_one_body(&judge.captured()[0], "jev-wire(high)");
    assert_target(&response, &answer, "mid");
    finish(rt, server).await;
}

#[test]
fn registered_wire_uses_api_key_resolution_precedence() {
    let config = Config::parse(
        "api-keys:\n  claude:\n  - models: [{name: two, alias: ς}, {name: one, alias: σ}, {name: two, alias: 'σ(low)'}]\n    keys: [{api-key: synthetic-native}]\n",
    )
    .unwrap();
    let credentials: Vec<_> = ck_provider::credentials::from_config(&config)
        .into_iter()
        .map(Arc::new)
        .collect();
    let registry = Registry::build(&config, &credentials);
    let credential = &credentials[0];
    assert!("σ".go_eq_fold("ς"));
    let requested = ["Σ(high)", "Σ(low)"];
    let wires = requested.map(|model| registry::execution_models(&HashMap::new(), credential, model).0);
    assert_eq!(wires, [["one(high)"], ["two(low)"]]);
    // Both lookups formerly folded the same base, so they could never return
    // different rows in this registry, regardless of its hash iteration order.
    let admissions = [
        (requested[0], ["one(high)", "two(high)"]),
        (requested[1], ["one(low)", "two(low)"]),
    ];
    assert_eq!(
        admissions.map(|(model, wires)| {
            wires.map(|wire| registry.registered_judge_wire(credential, model, wire).is_some())
        }),
        [[true, false], [false, true]],
    );
}

// The exact credential prefix is `jev`; the requested `JEV/grade` does not strip it, stays
// unmatched and resolves to no registered wire. Neither the native filter nor the private
// Chat judge may send the invented name: zero judge POSTs of either protocol.
#[tokio::test]
async fn system_one_non_compat_mixed_case_prefix_sends_no_judge_request() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = claude_jev_service(
        &answer,
        &judge.url(),
        "JEV/grade",
        "prefix: jev\n      models: [{name: ordinary-wire, alias: grade}]",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    let trace = posts(&judge);
    assert!(trace.is_empty(), "unmatched judge sent {trace:?}");
    assert_target(&response, &answer, "cheap");
    finish(rt, server).await;
}

const CLAUDE_SSE_GRADE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"ordinary-wire\",\"stop_reason\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"4\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

// The valid direct mapping control: a non-compat registration whose requested public name
// resolves exactly to its configured wire must keep using the metered private Chat judge.
#[tokio::test]
async fn private_chat_non_compat_valid_direct_mapping_is_admitted() {
    assert_private_chat_non_compat_mapping("grade", "models: [{name: ordinary-wire, alias: grade}]").await;
}

#[tokio::test]
async fn private_chat_non_compat_selects_the_explicit_qualified_alias() {
    assert_private_chat_non_compat_mapping(
        "grade(high)",
        "models: [{name: jev-wire, alias: grade}, {name: ordinary-wire, alias: 'grade(high)'}]",
    )
    .await;
}

async fn assert_private_chat_non_compat_mapping(model: &str, entry: &str) {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::sse(CLAUDE_SSE_GRADE)]).await;
    let (rt, addr, server) = claude_jev_service(&answer, &judge.url(), model, entry).await;
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    let trace = posts(&judge);
    assert_eq!(
        trace.len(),
        1,
        "the valid private judge did not send exactly one Chat request: {trace:?}"
    );
    assert_eq!(trace[0].0, "POST");
    assert!(
        trace[0].1.starts_with("/v1/messages"),
        "private judge path: {:?}",
        trace[0].1
    );
    assert_eq!(trace[0].2, "ordinary-wire");
    assert_target(&response, &answer, "top");
    finish(rt, server).await;
}
