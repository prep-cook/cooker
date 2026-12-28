//! What an image costs that a Codex account draws with the image tool of another model.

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

/// The configured model is never sent: the request names the main model of images.
#[tokio::test]
async fn an_image_costs_what_the_model_that_was_sent_costs() {
    let upstream = StreamUpstream::start([Reply::sse(DRAWN)]).await;
    let dir = tempfile::tempdir().unwrap();
    let entries = format!(
        "api-keys:\n  codex:\n    - {{name: up-a, base-url: '{}', keys: [{{api-key: key-a}}], models: [{{name: configured, alias: grok-imagine-image}}]}}\n",
        upstream.url()
    );
    let (_counts, writer, mut rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    let costs = &mut Arc::get_mut(&mut rt).unwrap().costs;
    Arc::get_mut(costs).unwrap().price = Some(|_, model, tokens| match model {
        "gpt-5.4-mini" => Some(tokens.input + 10 * tokens.output),
        "gpt-image-2" => Some(100 * tokens.input + 1_000 * tokens.output),
        _ => None,
    });
    let request = r#"{"model":"grok-imagine-image","prompt":"a cat"}"#;
    let response = ask(&rt, ("/v1/images/generations", request)).await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    let rows: Vec<_> = rt.costs.report(days, Group::Model).into_iter().collect();
    let expected = Counts {
        requests: 1,
        input_tokens: 55,
        output_tokens: 1_062,
        cost_nano_usd: (5 + 60) + (5_000 + 1_056_000),
        ..Counts::default()
    };
    assert_eq!(rows, [("grok-imagine-image".to_owned(), expected)]);
    writer.shutdown().await.unwrap();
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
