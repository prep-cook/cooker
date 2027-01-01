//! The reasoning level a routed request reaches its model with.

use stream_upstream::{Reply, StreamUpstream};

use super::*;

/// `smart` over `models`, all served by one OpenAI-compatible key; `top` alone is measured.
/// The judge is unregistered, so difficulty is heuristic.
async fn measured_service(
    answer: &StreamUpstream,
    models: &str,
) -> (
    Arc<Runtime>,
    std::net::SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let cache = std::env::temp_dir().join(format!("ck-effort-{}.json", uuid::Uuid::new_v4().simple()));
    let rows = serde_json::json!([{"name":"Top One","evaluations":{"artificial_analysis_intelligence_index":70},
        "artificial_analysis_intelligence_index_cost":{"cost_per_task":{"total_cost":3}}}]);
    std::fs::write(&cache, serde_json::json!({"fetchedAt":0,"data":rows}).to_string()).unwrap();
    let config = format!(
        "artificial-analysis: {{cache-file: '{}'}}\napi-keys:\n  openai-compatibility:\n    - name: answer\n      base-url: {}/v1\n      keys: [{{api-key: synthetic-answer}}]\n      models: [{{name: up-cheap, alias: cheap, thinking: {{levels: [low, medium, high]}}}}, {{name: up-top, alias: top, display-name: Top One, thinking: {{levels: [low, medium, high]}}}}]\nmodel-routers:\n  - {{name: smart, judge: nobody, models: {models}}}\nrouting:\n  session-affinity: true\n",
        cache.display(),
        answer.url(),
    );
    let service = serving(&config).await;
    std::fs::remove_file(cache).unwrap();
    assert!(service.0.aa_benchmarks.snapshot().is_some(), "the catalog did not load");
    service
}

async fn ask(addr: std::net::SocketAddr, model: &str, headers: &str) -> String {
    let body = CHAT.replace("\"smart\"", &format!("\"{model}\""));
    let mut client = send_chat(addr, &body, headers).await;
    response_text(&mut client).await
}

fn sent(upstream: &StreamUpstream) -> Vec<(String, serde_json::Value)> {
    upstream
        .captured()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            (wire_model(request), body["reasoning_effort"].clone())
        })
        .collect()
}

#[tokio::test]
async fn a_session_binding_keeps_no_client_suffix() {
    let answer = StreamUpstream::start([Reply::json(REPLY), Reply::json(REPLY)]).await;
    let (rt, addr, server) = measured_service(&answer, "[top]").await;
    for model in ["smart(xhigh)", "smart(low)"] {
        let response = ask(addr, model, "x-session-id: one\r\n").await;
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    }
    assert_eq!(
        sent(&answer),
        [("up-top".into(), "high".into()), ("up-top".into(), "low".into())]
    );
    finish(rt, server).await;
}

#[tokio::test]
async fn an_entry_pinned_to_an_unsupported_level_snaps() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let (rt, addr, server) = measured_service(&answer, "['cheap(xhigh)']").await;
    let response = ask(addr, "smart", "").await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert_eq!(sent(&answer), [("up-cheap".into(), "high".into())]);
    finish(rt, server).await;
}

#[tokio::test]
async fn a_measured_variant_at_an_unsupported_level_stays_rated() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let (rt, addr, server) = measured_service(&answer, "[cheap, 'top(xhigh)']").await;
    let response = ask(addr, "smart", "").await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert_eq!(sent(&answer), [("up-top".into(), "high".into())]);
    finish(rt, server).await;
}

#[tokio::test]
async fn an_unmeasured_implicit_router_starts_on_the_newest_model() {
    let statics = ck_provider::registry::dynamic::static_definitions("claude").unwrap();
    let created: Vec<(String, i64)> = statics
        .iter()
        .map(|info| (info.id.clone(), info.raw["created"].as_i64().unwrap_or(0)))
        .collect();
    let newest = created
        .iter()
        .reduce(|newest, next| if next.1 > newest.1 { next } else { newest })
        .unwrap();
    assert!(
        created[0].1 < newest.1,
        "the first registered model is already the newest"
    );
    let upstream = StreamUpstream::start([Reply::status(400, "application/json", BOOM)]).await;
    let (rt, addr, server) = serving(&format!(
        "api-keys:\n  claude:\n    - base-url: {}\n      keys: [{{api-key: synthetic-native}}]\nmodel-catalog:\n  - {{match: '**', overrides: {{default-max-tokens: 1024}}}}\nmodel-routers:\n  - {{name: smart, judge: nobody}}\n",
        upstream.url()
    ))
    .await;
    let response = ask(addr, "smart", "").await;
    assert!(!upstream.captured().is_empty(), "{response}");
    assert_eq!(wire_model(&upstream.captured()[0]), newest.0);
    finish(rt, server).await;
}

#[tokio::test]
async fn a_routed_suffix_on_a_configured_claude_model_snaps_to_its_declared_levels() {
    let upstream = StreamUpstream::start([Reply::status(400, "application/json", BOOM)]).await;
    let (rt, addr, server) = serving(&format!(
        "api-keys:\n  claude:\n    - base-url: {}\n      keys: [{{api-key: synthetic-native}}]\n      models: [{{name: up-top, alias: top, thinking: {{levels: [low, medium, high]}}}}]\nmodel-catalog:\n  - {{match: '**', overrides: {{default-max-tokens: 1024}}}}\nmodel-routers:\n  - {{name: smart, judge: nobody, models: [top]}}\n",
        upstream.url()
    ))
    .await;
    ask(addr, "smart(xhigh)", "").await;
    let body: serde_json::Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(body["output_config"]["effort"], "high", "{body}");
    finish(rt, server).await;
}

#[tokio::test]
async fn a_direct_suffix_on_a_renamed_model_snaps_to_its_declared_levels() {
    for (family, field) in [
        ("claude", "/output_config/effort"),
        ("openai-compatibility", "/reasoning_effort"),
    ] {
        let upstream = StreamUpstream::start([Reply::status(400, "application/json", BOOM)]).await;
        let (rt, addr, server) = serving(&format!(
            "api-keys:\n  {family}:\n    - name: up\n      base-url: {}\n      keys: [{{api-key: synthetic-native}}]\n      models: [{{name: up-top, alias: top, thinking: {{levels: [low, medium, high]}}}}]\nmodel-catalog:\n  - {{match: '**', overrides: {{default-max-tokens: 1024}}}}\n",
            upstream.url()
        ))
        .await;
        let response = ask(addr, "top(xhigh)", "").await;
        let captured = upstream.captured();
        assert_eq!(captured.len(), 1, "{family}: {response}");
        let body: serde_json::Value = serde_json::from_slice(&captured[0].body).unwrap();
        assert_eq!(body.pointer(field), Some(&"high".into()), "{family}: {body}");
        finish(rt, server).await;
    }
}
