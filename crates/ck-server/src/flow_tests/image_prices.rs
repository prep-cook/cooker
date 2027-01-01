//! The main model and its image tool each have their own price.

use std::sync::Arc;

use super::chat_rejection::configured_quota_runtime;
use super::codex_bootstrap::ask;
use super::stream_upstream::{Reply, StreamUpstream};
use crate::observability::usage_costs::{Counts, Group};

/// A finished image: 5 and 6 tokens of the main model, 50 and 1,056 of the tool's.
const DRAWN: &str = concat!(
    "data: {\"type\":\"response.created\",\"response\":{\"created_at\":5}}\n\n",
    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"image_generation_call\",\"status\":\"completed\",\"result\":\"AAEC\"}}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"created_at\":5,\"status\":\"completed\",\"tools\":[{\"type\":\"image_generation\",\"model\":\"gpt-image-2\"}],",
    "\"usage\":{\"input_tokens\":5,\"output_tokens\":6,\"total_tokens\":11},",
    "\"tool_usage\":{\"image_gen\":{\"input_tokens\":50,\"output_tokens\":1056,\"total_tokens\":1106}}}}\n\n",
);

#[tokio::test]
async fn listed_served_codex_sign_in_checks_prices_and_sends_the_image_tool() {
    use crate::store::credential_store::CredentialDb;
    use ck_config::Config;

    let upstream = StreamUpstream::start([Reply::sse(DRAWN)]).await;
    let dir = tempfile::tempdir().unwrap();
    let db = CredentialDb::initialize(Arc::new(
        crate::testing::config_store(&dir.path().join("cooker.db")).unwrap(),
    ))
    .unwrap();
    let mut config = Config::parse("multimedia: {gpt-image-2-base-model: gpt-fixture-image-base}\noauth: {model-alias: {codex: [{name: gpt-image-2, alias: painter}]}}\n").unwrap();
    config.auth_dir = db.auth_dir();
    let path = config.auth_dir.join("codex.json");
    let bytes = br#"{"type":"codex","plan_type":"plus","access_token":"fixture"}"#;
    db.save(&path, bytes).unwrap();
    let mut credential = ck_provider::credentials::from_file(&config.auth_dir, &path, bytes)
        .unwrap()
        .unwrap();
    credential.attributes.insert("base_url".into(), upstream.url());
    let rt = crate::testing::runtime_with_db(config, vec![credential], db);
    let request = ("/v1/images/generations", r#"{"model":"painter","prompt":"a cat"}"#);
    let tool_rate = "{match: gpt-image-2, input: 1, output: 1}";
    super::chat_rejection::usd_limit(&rt, "1", tool_rate);
    let denied = ask(&rt, request).await;
    assert!(
        denied.starts_with("HTTP/1.1 403 ") && denied.contains("no price"),
        "{denied}"
    );
    assert_eq!(upstream.requests(), 0);
    super::chat_rejection::usd_limit(
        &rt,
        "1",
        &format!("{tool_rate}, {{match: gpt-fixture-image-base, input: 1, output: 1}}"),
    );
    let accepted = ask(&rt, request).await;
    assert!(accepted.starts_with("HTTP/1.1 200 "), "{accepted}");
    let sent = upstream.captured();
    assert_eq!(sent[0].path, "/responses");
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["model"], "gpt-fixture-image-base");
    assert_eq!(body["tools"][0]["model"], "gpt-image-2");
}

/// The configured model is never sent: the request names the main model of images.
#[tokio::test]
async fn an_image_costs_what_the_model_that_was_sent_costs() {
    image_cost(DRAWN.to_owned(), 5_000 + 1_056_000).await;
}

#[tokio::test]
async fn an_unnamed_tool_costs_the_sent_rate() {
    let drawn = DRAWN.replace(r#""tools":[{"type":"image_generation","model":"gpt-image-2"}],"#, "");
    image_cost(drawn, 500 + 105_600).await;
}

#[tokio::test]
async fn responses_charges_the_image_tool_named_in_the_request() {
    let rates = "{match: main, input: 1, output: 1}, {match: gpt-image-2, input: 1, output: 4}";
    named_tool_cost("gpt-image-2", rates, 12_000).await;
}

#[tokio::test]
async fn official_image_rate_charges_tokens_from_the_responses_tool() {
    named_tool_cost("gpt-image-2.6-flare", "{match: main, input: 1, output: 1}", 90_000).await;
}

async fn named_tool_cost(tool: &str, rates: &str, cost: u64) {
    let reply = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"model\":\"main\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"model\":\"main\",\"status\":\"completed\",\"output\":[],",
        "\"tool_usage\":{\"image_gen\":{\"output_tokens\":3,\"total_tokens\":3}}}}\n\n",
    );
    let upstream = StreamUpstream::start([Reply::sse(reply)]).await;
    let dir = tempfile::tempdir().unwrap();
    let entries = format!(
        "api-keys:\n  codex:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: main}}]}}\n",
        upstream.url()
    );
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    super::chat_rejection::usd_limit(&rt, "1", rates);
    let request = serde_json::json!({"model":"main","input":"hi","tools":[{"type":"image_generation","model":tool}]});
    let response = ask(&rt, ("/v1/responses", &request.to_string())).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let sent: serde_json::Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(sent["tools"][0]["model"], tool);
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), cost);
}

#[tokio::test]
async fn meta_charges_the_sent_image_tool() {
    responses_cost("meta", "muse-spark-1.3", true).await;
}

#[tokio::test]
async fn xai_charges_the_sent_image_tool() {
    responses_cost("xai", "grok-4.6", true).await;
}

#[tokio::test]
async fn compat_charges_the_sent_image_tool() {
    responses_cost("openai-compatibility", "main", true).await;
}

#[tokio::test]
async fn kimi_charges_the_sent_image_tool() {
    responses_cost("kimi", "kimi-k3", true).await;
}

#[tokio::test]
async fn copilot_charges_the_sent_image_tool() {
    responses_cost("copilot", "copilot/gpt-5.3-codex", true).await;
}

#[tokio::test]
async fn copilot_admits_and_charges_the_prefixed_model() {
    responses_cost("copilot", "copilot/gpt-5.3-codex", false).await;
}

async fn responses_cost(provider: &str, model: &str, image: bool) {
    use serde_json::json;

    let wire = model.strip_prefix("copilot/").unwrap_or(model);
    let mut request = json!({"model":model,"input":"hi"});
    let mut reply = json!({"id":"r","object":"response","model":wire,"status":"completed","output":[],
        "usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}});
    if image {
        request["tools"] = json!([{"type":"image_generation","model":"gpt-image-2"}]);
        reply["tool_usage"] = json!({"image_gen":{"output_tokens":3,"total_tokens":3}});
    }
    let reply = if matches!(provider, "meta" | "xai") {
        let created =
            json!({"type":"response.created","response":{"id":"r","model":wire,"status":"in_progress","output":[]}});
        let completed = json!({"type":"response.completed","response":reply});
        Reply::sse(format!("data: {created}\n\ndata: {completed}\n\n"))
    } else {
        Reply::json(reply.to_string())
    };
    let upstream = StreamUpstream::start([reply]).await;
    let dir = tempfile::tempdir().unwrap();
    let api_key = matches!(provider, "openai-compatibility" | "xai");
    let entries = if api_key {
        format!(
            "api-keys:\n  {provider}:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: {model}}}]}}\n",
            upstream.url()
        )
    } else {
        String::new()
    };
    let order = if api_key { "up-a" } else { provider };
    let (counts, writer, mut rt) = configured_quota_runtime(&dir, &entries, order).await;
    if !api_key {
        let mut base = upstream.url();
        if provider == "copilot" {
            Arc::get_mut(&mut rt).unwrap().executors.devices.copilot =
                ck_provider::copilot::CopilotExecutor::default().with_api_host(&base);
            base = "https://api.individual.githubcopilot.com".into();
        }
        let login =
            json!({"type":provider,"access_token":"fake-access","expired":"2099-01-01T00:00:00Z","base_url":base});
        let auth = &rt.config().auth_dir;
        let credential = ck_provider::credentials::from_file(auth, &auth.join("up.json"), login.to_string().as_bytes());
        assert!(rt.store().add_runtime(credential.unwrap().unwrap()));
    }
    let rates = format!("{{match: {model}, input: 1, output: 2}}, {{match: gpt-image-2, input: 1, output: 4}}");
    super::chat_rejection::usd_limit(&rt, "1", &rates);
    let response = ask(&rt, ("/v1/responses", &request.to_string())).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let sent: serde_json::Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(sent["model"], wire);
    if image {
        assert_eq!(sent["tools"][0]["model"], "gpt-image-2");
    }
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), if image { 17_000 } else { 5_000 });
}

async fn image_cost(drawn: String, tool_cost: u64) {
    let upstream = StreamUpstream::start([Reply::sse(drawn)]).await;
    let dir = tempfile::tempdir().unwrap();
    let entries = format!(
        "api-keys:\n  codex:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: configured, alias: grok-imagine-image}}]}}\n",
        upstream.url()
    );
    let (counts, writer, mut rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    let costs = &mut Arc::get_mut(&mut rt).unwrap().costs;
    Arc::get_mut(costs).unwrap().price = Some(|_, model, tokens| match model {
        "gpt-5.6-luna" => Some(tokens.input + 10 * tokens.output),
        "grok-imagine-image" => Some(10 * tokens.input + 100 * tokens.output),
        "gpt-image-2" => Some(100 * tokens.input + 1_000 * tokens.output),
        _ => None,
    });
    let request = r#"{"model":"grok-imagine-image","prompt":"a cat"}"#;
    let rates = "{match: gpt-5.6-luna, input: 1, output: 1}, {match: grok-imagine-image, input: 1, output: 1}";
    super::chat_rejection::usd_limit(&rt, "1", rates);
    let response = ask(&rt, ("/v1/images/generations", request)).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    let rows: Vec<_> = rt.costs.report(days, Group::Model).into_iter().collect();
    let expected = Counts {
        requests: 1,
        input_tokens: 55,
        output_tokens: 1_062,
        cost_nano_usd: (5 + 60) + tool_cost,
        ..Counts::default()
    };
    assert_eq!(rows, [("grok-imagine-image".to_owned(), expected)]);
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), expected.cost_nano_usd);
}

#[tokio::test]
async fn model_prices_at_settlement_use_current_config_without_repricing_prior_attempts() {
    use std::time::Duration;

    use ck_config::Config;
    use tokio::sync::oneshot;

    use super::chat_rejection::{assert_chat_success, charged_chat_reply, start_owner_chat};

    let reply = charged_chat_reply();
    let upstream = StreamUpstream::start([Reply::json(reply.clone()), Reply::json(reply.clone())]).await;
    let entries = |rates, group| {
        format!(
            r#"
model-prices: [{{match: upstream, input: {rates}, output: 2}}]
api-keys:
  openai-compatibility:
    - name: fixture
      base-url: '{}/v1'
      keys: [{{api-key: fixture-key}}]
      models: [{{name: upstream, alias: pool}}]
{group}
"#,
            upstream.url()
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries(1, ""), "fixture").await;
    let request = r#"{"model":"pool","messages":[{"role":"user","content":"hi"}]}"#;
    let report = || {
        let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
        rt.costs.report(days, Group::Model)["pool"]
    };
    let (mut first, server) = start_owner_chat(&rt, request).await;
    assert_chat_success(&mut first, &reply).await;
    assert_eq!(report().cost_nano_usd, 11_000);
    server.abort();

    let (ready, held) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *rt.before_settlement.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    let (mut second, server) = start_owner_chat(&rt, request).await;
    tokio::time::timeout(Duration::from_secs(10), held)
        .await
        .unwrap()
        .unwrap();
    let mut config = Config::parse(&format!(
        "{}access: {{api-keys: [plain-key, {{key: demo-key, limit: {{tokens: 100, reset: never}}}}]}}\n",
        entries(
            5,
            "      prices: {multiplier: 2, models: [{match: upstream, output: 3}]}"
        )
    ))
    .unwrap();
    config.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(config));
    assert_eq!(report().cost_nano_usd, 11_000);
    resume.send(()).unwrap();
    assert_chat_success(&mut second, &reply).await;
    assert_eq!(report().cost_nano_usd, 34_000);
    assert_eq!(report().requests, 2);
    server.abort();
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 14);
}

#[tokio::test]
async fn model_prices_keep_the_streams_group_multiplier_after_a_header_edit() {
    use ck_config::Config;
    use tokio::io::AsyncWriteExt as _;

    use super::client_leaves::{hold_responses_reply, read_until};
    use super::{head, response_text, serving};

    let upstream = hold_responses_reply().await;
    let config = format!(
        r#"model-prices: [{{match: gpt-5.4, input: 1, output: 2}}]
api-keys:
  codex:
    - name: up-a
      base-url: '{}/v1'
      keys: [{{api-key: key-a}}]
      headers: {{x-fixture: before}}
      models: [{{name: gpt-5.4, alias: fast}}]
      prices: {{multiplier: 2}}
"#,
        upstream.base
    );
    let (rt, addr, server) = serving(&config).await;
    let request = r#"{"model":"fast","stream":true,"input":"hi"}"#;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    client
        .write_all(
            format!(
                "{}{request}",
                head(request).replace("/v1/chat/completions", "/v1/responses")
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    read_until(&mut client, "\"delta\":\"hi\"").await;

    let old_id = &rt.store.snapshot()[0].id;
    let mut next = Config::parse(&config.replace("x-fixture: before", "x-fixture: after")).unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    let reconcile = |config: Arc<Config>, rules| {
        let credentials = ck_provider::credentials::from_config(&config);
        rt.store
            .reconcile_publication(credentials, &Default::default(), Some((config, rules)));
    };
    assert!(rt.install_service_configuration(next, Some(reconcile)));
    assert_ne!(*old_id, rt.store.snapshot()[0].id);
    upstream.finish.notify_one();
    assert!(response_text(&mut client).await.contains("response.completed"));
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    let row = rt.costs.report(days, Group::Model)["fast"];
    assert_eq!((row.input_tokens, row.output_tokens, row.cost_nano_usd), (7, 2, 22_000));
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

const CHAT: (&str, &str) = (
    "/v1/chat/completions",
    r#"{"model":"up-model","messages":[{"role":"user","content":"hi"}]}"#,
);

#[tokio::test]
async fn usd_plain_answer_uses_the_recorded_rounding_and_a_raised_limit_applies_immediately() {
    use super::chat_rejection::{charged_chat_reply, usd_limit};
    let upstream = StreamUpstream::start([Reply::json(charged_chat_reply()), Reply::json(charged_chat_reply())]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut entries = super::two_entries(&upstream.url(), &upstream.url());
    entries.truncate(entries.find("    - {name: up-b").unwrap());
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    usd_limit(&rt, "0.000011", "{match: up-model, input: 1.0002, output: 2.0002}");
    let response = ask(&rt, CHAT).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let used = || rt.control.quota().standing("key-2").unwrap().used;
    assert_eq!(used(), 11_001);
    let refused = ask(&rt, CHAT).await;
    assert!(
        refused.starts_with("HTTP/1.1 429 ") && refused.contains("insufficient_quota") && refused.contains("USD"),
        "{refused}"
    );
    assert_eq!(upstream.requests(), 1);
    usd_limit(&rt, "1", "{match: up-model, input: 0, output: 1}");
    assert_eq!(used(), 11_001);
    let response = ask(&rt, CHAT).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    assert_eq!(rt.costs.report(days, Group::ClientKey)["key-2"].cost_nano_usd, 15_001);
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 15_001);
}

#[tokio::test]
async fn usd_only_sends_to_a_group_with_both_rates_even_on_a_router() {
    use super::chat_rejection::{charged_chat_reply, usd_limit};
    let a = StreamUpstream::start([]).await;
    let b = StreamUpstream::start([Reply::json(charged_chat_reply()), Reply::json(charged_chat_reply())]).await;
    let dir = tempfile::tempdir().unwrap();
    let entries = super::two_entries(&a.url(), &b.url()).replace(
        "name: up-b,",
        "name: up-b, prices: {models: [{match: up-model, output: 0}]},",
    );
    let entries = format!("{entries}model-routers: [{{name: smart, judge: judge, models: [up-model]}}]\n");
    let (_, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a, up-b").await;
    let router = CHAT.1.replace("up-model", "smart");
    for body in [CHAT.1, &router] {
        usd_limit(&rt, "1", "");
        let response = ask(&rt, (CHAT.0, body)).await;
        assert!(
            response.starts_with("HTTP/1.1 403 ") && response.contains("no price") && response.contains("operator"),
            "{response}"
        );
        usd_limit(&rt, "1", "{match: up-model, input: 0}");
        let response = ask(&rt, (CHAT.0, body)).await;
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    }
    assert_eq!((a.requests(), b.requests()), (0, 2));
    assert_eq!(rt.control.quota().standing("key-2").unwrap().used, 0);
    writer.shutdown().await.unwrap();
}
