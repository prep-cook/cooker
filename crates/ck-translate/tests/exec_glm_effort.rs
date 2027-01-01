//! GLM effort fidelity.
mod support;

use ck_provider::codec::{Operation, event::Direction};
use ck_provider::exec::ResolvedModel;
use ck_provider::registry::{ModelInfo, ThinkingSupport};
use ck_provider::types::Execute;
use ck_provider::{claude::ClaudeExecutor, openai_compat::OpenAICompatExecutor, pipeline};
use ck_translate::anthropic;
use serde_json::{Value, json};
use support::upstream::{Reply, StreamUpstream};
use support::{Exchange, Streams, credential, fence, identity};

const LIMIT: u64 = 1 << 20;
const RESPONSE: &str = r#"{"id":"g1","created":1,"model":"glm-5.3","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
const MESSAGE: &str = r#"{"id":"g1","type":"message","role":"assistant","model":"glm-5.3","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;

fn configured(model: &str) -> ResolvedModel {
    ResolvedModel {
        info: ModelInfo {
            id: model.into(),
            kind: "openai-compatibility".into(),
            thinking: Some(ThinkingSupport {
                levels: ck_provider::thinking::glm::default_levels(model),
                ..Default::default()
            }),
            raw: Default::default(),
        },
        source: ck_provider::exec::ResolvedSource::ApiKey,
    }
}

#[tokio::test]
async fn glm_effort_snaps_to_supported_levels_before_send() {
    for (model, effort, expected) in [
        ("glm-5.3", "max", Some("max")),
        ("glm-5.3", "minimal", Some("low")),
        ("glm-5.3", "medium", Some("low")),
        ("glm-5.3", "xhigh", Some("high")),
        ("glm-5.3", "ultra", Some("max")),
        ("glm-5.3", "bogus", None),
        ("glm-5.3(high)", "medium", Some("high")),
        ("glm-5.3(medium)", "high", Some("low")),
        ("glm-5.3(xhigh)", "low", Some("high")),
        ("glm-5.3(max)", "low", Some("max")),
        ("glm-5.2", "xhigh", Some("xhigh")),
        ("glm-5.2", "minimal", Some("minimal")),
        ("glm-5.2", "max", Some("max")),
    ] {
        let upstream = StreamUpstream::start([Reply::json(RESPONSE)]).await;
        let exchange = Exchange::new(
            credential("openai-compatible-glm", &upstream.url(), "test"),
            model,
            "/v1/chat/completions",
        );
        let body =
            json!({"model":"client-model","messages":[{"role":"user","content":"hi"}],"reasoning_effort":effort});
        let executor = OpenAICompatExecutor::with_client(wreq::Client::new());
        chat(&executor, &exchange, &body, &configured(model))
            .await
            .unwrap_or_else(|error| panic!("{model} {effort}: {error}"));
        let captured = upstream.captured();
        assert_eq!(captured.len(), 1, "{model} {effort}");
        let sent: Value = serde_json::from_slice(&captured[0].body).unwrap();
        assert_eq!(
            sent.get("reasoning_effort"),
            expected.map(Value::from).as_ref(),
            "{model} {effort}"
        );
    }
}

async fn chat(
    executor: &OpenAICompatExecutor,
    exchange: &Exchange,
    body: &Value,
    resolved: &ResolvedModel,
) -> Result<(), String> {
    let streams = Streams::new();
    let mut attempt = exchange.attempt();
    attempt.resolved_model = Some(resolved);
    let mut upload = streams.request();
    let mut ingress = ck_translate::chat::request::Ingress::new(
        &mut upload,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        LIMIT,
    )
    .unwrap();
    let bytes = serde_json::to_vec(body).unwrap();
    let validated =
        fence(&mut ingress, &mut upload, &bytes, 1, &executor.capability(&attempt)).map_err(|e| e.to_string())?;
    let response = streams.response(&upload);
    let readers = streams.readers(response.id());
    let started = pipeline::start(
        executor,
        &attempt,
        &mut exchange.request(validated),
        &mut upload,
        response,
        readers,
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    started.producer.await.unwrap().map_err(|e| format!("{e:?}"))
}

#[tokio::test]
async fn messages_explicit_high_wins_over_disabled() {
    let upstream = StreamUpstream::start([Reply::json(MESSAGE)]).await;
    let exchange = Exchange::new(credential("claude", &upstream.url(), "test"), "glm-5.3", "/v1/messages");
    let body = json!({"model":"glm-5.3","max_tokens":64,"messages":[{"role":"user","content":"hi"}],"thinking":{"type":"disabled"},"output_config":{"effort":"high"}});
    let executor = ClaudeExecutor::new("http://127.0.0.1:1").unwrap();
    let streams = Streams::new();
    let attempt = exchange.attempt();
    let mut upload = streams.request();
    let mut ingress = anthropic::request::Ingress::new(
        &mut upload,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        LIMIT,
    )
    .unwrap();
    let bytes = serde_json::to_vec(&body).unwrap();
    let validated = fence(&mut ingress, &mut upload, &bytes, 1, &executor.capability(&attempt)).unwrap();
    let response = streams.response(&upload);
    let readers = streams.readers(response.id());
    let started = pipeline::start(
        &executor,
        &attempt,
        &mut exchange.request_with(validated, &bytes),
        &mut upload,
        response,
        readers,
    )
    .await
    .unwrap();
    started.producer.await.unwrap().unwrap();
    let sent: Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(sent["output_config"]["effort"], "high");
}
