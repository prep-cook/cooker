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
    Arc::get_mut(costs).unwrap().price = |_, model, tokens| match model {
        "gpt-5.4-mini" => Some(tokens.input + 10 * tokens.output),
        "gpt-image-2" => Some(100 * tokens.input + 1_000 * tokens.output),
        _ => None,
    };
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
