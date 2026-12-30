//! The models a client key may use, and how many requests it may have at once and in a minute.

use std::net::SocketAddr;

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::*;

const AT_ONCE: &str = "API key has too many requests at once";
const PER_MINUTE: &str = "API key has too many requests per minute";
const CHAT: &str = "POST /v1/chat/completions";
const FAST: &str = r#"{"model":"fast","messages":[{"role":"user","content":"hi"}]}"#;

/// Client keys `access`, over one account of `provider` at `upstream` that serves `models`.
fn config(access: &str, provider: &str, upstream: &StreamUpstream, models: &str) -> String {
    let base = match provider {
        "claude" | "gemini" => upstream.url(),
        _ => format!("{}/v1", upstream.url()),
    };
    format!(
        "access: {{api-keys: [{access}]}}\napi-keys:\n  {provider}:\n    - {{name: up-a, base-url: '{base}', keys: [{{api-key: key-a}}], models: [{models}]}}\n"
    )
}

async fn send(addr: SocketAddr, key: &str, route: &str, body: &str) -> TcpStream {
    let mut client = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{route} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {key}\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    client
}

async fn answer(addr: SocketAddr, key: &str, route: &str, body: &str) -> String {
    response_text(&mut send(addr, key, route, body).await).await
}

#[track_caller]
fn assert_status(answer: &str, status: u16, text: &str) {
    assert!(answer.starts_with(&format!("HTTP/1.1 {status} ")), "{answer}");
    assert!(answer.contains(text), "{answer}");
}

/// A route, its provider with the models it serves, the model of the request, and its body.
type Case = (&'static str, &'static str, &'static str, &'static str, &'static str);

const LANGUAGE: [Case; 9] = [
    (
        CHAT,
        "openai-compatibility",
        "{name: up-model, alias: fast}",
        "fast",
        FAST,
    ),
    (
        "POST /v1/responses",
        "codex",
        "{name: gpt-5.4, alias: fast}",
        "fast",
        r#"{"model":"fast","input":"hi"}"#,
    ),
    (
        "POST /backend-api/codex/responses",
        "codex",
        "{name: gpt-5.4, alias: fast}",
        "fast",
        r#"{"model":"fast","input":"hi","stream":true}"#,
    ),
    (
        "POST /v1/responses/compact",
        "codex",
        "{name: gpt-5.4, alias: fast}",
        "fast",
        r#"{"model":"fast","input":"hi"}"#,
    ),
    (
        "POST /v1/responses/input_tokens",
        "codex",
        "{name: gpt-5.4, alias: fast}",
        "fast",
        r#"{"model":"fast","input":"hi"}"#,
    ),
    (
        "POST /v1/messages",
        "claude",
        "{name: claude-sonnet-4-5-20250929, alias: fast}",
        "fast",
        r#"{"model":"fast","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
    ),
    (
        "POST /v1/messages/count_tokens",
        "claude",
        "{name: claude-sonnet-4-5-20250929, alias: fast}",
        "fast",
        r#"{"model":"fast","messages":[{"role":"user","content":"hi"}]}"#,
    ),
    (
        "POST /v1beta/models/fast:generateContent",
        "gemini",
        "{name: gemini-2.5-flash, alias: fast}",
        "fast",
        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
    ),
    (
        "POST /v1beta/models/fast:countTokens",
        "gemini",
        "{name: gemini-2.5-flash, alias: fast}",
        "fast",
        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
    ),
];

const MEDIA: [Case; 5] = [
    (
        "POST /v1/images/generations",
        "xai",
        "{name: grok-imagine-image}",
        "grok-imagine-image",
        r#"{"model":"grok-imagine-image","prompt":"a cat"}"#,
    ),
    (
        "POST /v1/images/edits",
        "xai",
        "{name: grok-imagine-image}",
        "grok-imagine-image",
        r#"{"model":"grok-imagine-image","prompt":"a cat","image":{"url":"data:image/png;base64,AAEC"}}"#,
    ),
    // A request that names no model asks for the default one.
    (
        "POST /v1/videos/generations",
        "xai",
        "{name: grok-imagine-video}",
        "grok-imagine-video",
        r#"{"prompt":"a cat"}"#,
    ),
    // The name the client wrote counts, not the model it is read as.
    (
        "POST /v1/audio/speech",
        "xai",
        "{name: grok-tts}",
        "tts-1",
        r#"{"model":"tts-1","input":"hi","voice":"alloy"}"#,
    ),
    (
        "POST /v1/tts",
        "xai",
        "{name: grok-tts}",
        "grok-tts",
        r#"{"text":"hi"}"#,
    ),
];

/// The same request under a key that may not use its model, then under one that may. The
/// unscripted upstream answers 501; only that it was asked counts.
async fn refused_then_allowed((route, provider, models, model, body): Case) {
    let upstream = StreamUpstream::start([]).await;
    let access = format!("{{key: other, models: [unrelated-*]}}, {{key: held, models: ['{model}']}}");
    let (_rt, addr, server) = serving(&config(&access, provider, &upstream, models)).await;
    let refused = answer(addr, "other", route, body).await;
    assert_status(&refused, 403, &format!("API key may not use model {model}"));
    assert_eq!(upstream.requests(), 0, "{route}: a refused request went upstream");
    let allowed = answer(addr, "held", route, body).await;
    assert!(!allowed.contains("API key may not"), "{route}: {allowed}");
    // Input tokens may be counted here, and this account has no endpoint that counts them.
    if !route.ends_with("_tokens") {
        assert!(upstream.requests() > 0, "{route}: {allowed}");
    }
    server.abort();
}

#[tokio::test]
async fn a_language_route_refuses_a_model_its_key_may_not_use() {
    for case in LANGUAGE {
        refused_then_allowed(case).await;
    }
}

#[tokio::test]
async fn a_media_route_refuses_a_model_its_key_may_not_use() {
    for case in MEDIA {
        refused_then_allowed(case).await;
    }
}

/// The name asked for counts: an alias, whatever its thinking suffix, not the model behind it.
#[tokio::test]
async fn an_alias_is_checked_as_asked_without_its_thinking_suffix() {
    let upstream = StreamUpstream::start([]).await;
    let access = "{key: alias, models: [FAST]}, {key: behind, models: [up-model]}";
    let models = "{name: up-model, alias: fast}";
    let (_rt, addr, server) = serving(&config(access, "openai-compatibility", &upstream, models)).await;
    let suffixed = FAST.replace("fast", "fast(high)");
    let refused = answer(addr, "behind", CHAT, &suffixed).await;
    assert_status(&refused, 403, "API key may not use model fast(high)");
    assert_eq!(upstream.requests(), 0);
    answer(addr, "alias", CHAT, &suffixed).await;
    assert_eq!(upstream.requests(), 1);
    server.abort();
}

#[tokio::test]
async fn a_model_named_beside_the_requests_own_counts_as_well() {
    let tool = r#"{"model":"fast","input":"hi","tools":[{"type":"image_generation","model":"gpt-image-2"}]}"#;
    let fallback = r#"{"model":"fast","max_tokens":32,"messages":[{"role":"user","content":"hi"}],"fallbacks":[{"model":"slow"}]}"#;
    for (route, provider, model, body, refused) in [
        ("POST /v1/responses", "codex", "gpt-5.4", tool, "gpt-image-2"),
        (
            "POST /v1/messages",
            "claude",
            "claude-sonnet-4-5-20250929",
            fallback,
            "slow",
        ),
    ] {
        let upstream = StreamUpstream::start([]).await;
        let access = format!("{{key: held, models: [fast]}}, {{key: both, models: [fast, {refused}]}}");
        let models = format!("{{name: {model}, alias: fast}}");
        let (_rt, addr, server) = serving(&config(&access, provider, &upstream, &models)).await;
        let refusal = answer(addr, "held", route, body).await;
        assert_status(&refusal, 403, &format!("API key may not use model {refused}"));
        assert_eq!(upstream.requests(), 0, "{route}");
        let allowed = answer(addr, "both", route, body).await;
        assert!(!allowed.contains("API key may not"), "{route}: {allowed}");
        server.abort();
    }
}

#[tokio::test]
async fn usd_checks_named_tools_and_fallbacks_before_dispatch() {
    let tool = r#"{"model":"fast","input":"hi","tools":[{"type":"image_generation","model":"unknown-price"}]}"#;
    let fallback = r#"{"model":"fast","max_tokens":32,"messages":[{"role":"user","content":"hi"}],"fallbacks":[{"model":"unknown-price"}]}"#;
    for (route, provider, body) in [
        ("POST /v1/responses", "codex", tool),
        ("POST /v1/messages", "claude", fallback),
    ] {
        let upstream = StreamUpstream::start([]).await;
        let yaml = config(
            "{key: held, limit: {usd: 1, reset: never}}",
            provider,
            &upstream,
            "{name: main-model, alias: fast}",
        );
        let yaml = format!("{yaml}\nmodel-prices: [{{match: main-model, input: 0, output: 1}}]\n");
        let (_rt, addr, server) = serving(&yaml).await;
        let refusal = answer(addr, "held", route, body).await;
        assert_status(&refusal, 403, "no price");
        assert_eq!(upstream.requests(), 0, "{route}");
        server.abort();
    }
}

#[tokio::test]
async fn a_model_list_leaves_out_what_the_key_may_not_use() {
    let upstream = StreamUpstream::start([]).await;
    let access = "plain, {key: held, models: ['fast*']}";
    let models = "{name: up-a, alias: fast}, {name: up-b, alias: slow}";
    let (_rt, addr, server) = serving(&config(access, "openai-compatibility", &upstream, models)).await;
    for list in ["GET /v1/models", "GET /v1beta/models"] {
        let all = answer(addr, "plain", list, "").await;
        assert!(all.contains("fast") && all.contains("slow"), "{list}: {all}");
        let some = answer(addr, "held", list, "").await;
        assert!(some.contains("fast") && !some.contains("slow"), "{list}: {some}");
    }
    for route in ["GET /v1/models/", "GET /v1beta/models/"] {
        let body = |answer: String| answer.split_once("\r\n\r\n").unwrap().1.to_owned();
        let known = answer(addr, "held", &format!("{route}fast"), "").await;
        assert!(known.starts_with("HTTP/1.1 200 "), "{known}");
        let hidden = answer(addr, "held", &format!("{route}slow"), "").await;
        let unknown = answer(addr, "held", &format!("{route}none"), "").await;
        assert_eq!(hidden.lines().next(), unknown.lines().next());
        assert_eq!(body(hidden).replace("slow", "none"), body(unknown));
    }
    server.abort();
}

/// Sends `FAST` until its place is free; any other refusal fails the test.
async fn free_again(addr: SocketAddr) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let answer = answer(addr, "held", CHAT, FAST).await;
        if !answer.contains(AT_ONCE) {
            return answer;
        }
        assert!(tokio::time::Instant::now() < deadline, "the place was never given back");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

const STREAMED: &str = concat!(
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_place_is_given_back_however_its_request_ends() {
    let first = Arc::new(tokio::sync::Notify::new());
    let upstream = StreamUpstream::start([
        Reply::sse(STREAMED).pause_reply(first.clone()),
        Reply::status(
            400,
            "application/json",
            r#"{"error":{"message":"bad","type":"invalid_request_error"}}"#,
        ),
        Reply::json(REPLY),
        Reply::json(REPLY).pause_reply(Arc::default()),
        Reply::json(REPLY),
    ])
    .await;
    let access = "{key: held, models: [fast], max-concurrent-requests: 1}, plain";
    let models = "{name: up-model, alias: fast}";
    let (_rt, addr, server) = serving(&config(access, "openai-compatibility", &upstream, models)).await;

    // A refused model.
    for _ in 0..2 {
        let refused = answer(addr, "held", CHAT, &FAST.replace("fast", "slow")).await;
        assert_status(&refused, 403, "API key may not use model slow");
    }
    let streamed = FAST.replace(r#""model""#, r#""stream":true,"model""#);
    let mut running = send(addr, "held", CHAT, &streamed).await;
    upstream.received(0).await;
    let full = answer(addr, "held", CHAT, FAST).await;
    assert_status(&full, 429, AT_ONCE);
    assert!(!full.to_ascii_lowercase().contains("retry-after"), "{full}");
    assert_status(&answer(addr, "held", "GET /v1/models", "").await, 200, "fast");
    assert_eq!(upstream.requests(), 1);
    // The client that has read the end of its stream finds the place free, then after an error.
    first.notify_one();
    assert_status(&response_text(&mut running).await, 200, "[DONE]");
    assert_status(&answer(addr, "held", CHAT, FAST).await, 400, "bad");
    assert_status(&free_again(addr).await, 200, "hi");

    let running = send(addr, "held", CHAT, FAST).await;
    upstream.received(3).await;
    assert_status(&answer(addr, "held", CHAT, FAST).await, 429, AT_ONCE);
    drop(running);
    assert_status(&free_again(addr).await, 200, "hi");
    server.abort();
}

#[tokio::test]
async fn a_minute_counts_admitted_requests_and_follows_a_changed_entry() {
    let upstream = StreamUpstream::start([Reply::json(REPLY), Reply::json(REPLY)]).await;
    let models = "{name: up-model, alias: fast}";
    let text = |per_minute: u32| {
        let access = format!("{{key: held, models: [fast], requests-per-minute: {per_minute}}}");
        config(&access, "openai-compatibility", &upstream, models)
    };
    let (rt, addr, server) = serving(&text(1)).await;
    let refused = answer(addr, "held", CHAT, &FAST.replace("fast", "slow")).await;
    assert_status(&refused, 403, "slow");
    answer(addr, "held", "GET /v1/models", "").await;
    assert_status(&answer(addr, "held", CHAT, FAST).await, 200, "hi");
    let full = answer(addr, "held", CHAT, FAST).await;
    assert_status(&full, 429, PER_MINUTE);
    let wait: u64 = (full.lines())
        .find_map(|line| line.to_ascii_lowercase().strip_prefix("retry-after: ")?.parse().ok())
        .unwrap_or_else(|| panic!("{full}"));
    assert!((1..=60).contains(&wait), "{full}");

    publish(&rt, &text(2));
    assert_status(&answer(addr, "held", CHAT, FAST).await, 200, "hi");
    assert_status(&answer(addr, "held", CHAT, FAST).await, 429, PER_MINUTE);
    assert_eq!(upstream.requests(), 2);
    let count = answer(addr, "held", "POST /v1/messages/count_tokens", FAST).await;
    assert!(!count.contains(PER_MINUTE), "{count}");
    server.abort();
}

type Socket = tokio_tungstenite::WebSocketStream<TcpStream>;

/// A Responses WebSocket of the key `held`.
async fn socket(addr: SocketAddr) -> Socket {
    let mut request = format!("ws://{addr}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer held".parse().unwrap());
    let stream = TcpStream::connect(addr).await.unwrap();
    tokio_tungstenite::client_async(request, stream).await.unwrap().0
}

/// Sends a turn that names `model` and reads to its `error` event.
async fn failed_turn(client: &mut Socket, model: &str) -> serde_json::Value {
    let turn = format!(r#"{{"type":"response.create","model":"{model}","input":"hi","store":false}}"#);
    client.send(Message::text(turn)).await.unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), client.next()).await;
        let message = message.unwrap().unwrap().unwrap();
        let Ok(text) = message.to_text() else { continue };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        if event["type"] == "error" {
            return event;
        }
    }
}

/// Each turn of a Responses WebSocket is a request; the socket itself is none.
#[tokio::test]
async fn a_websocket_turn_is_held_to_its_key() {
    let upstream = StreamUpstream::start([]).await;
    let access = "{key: held, models: [fast], requests-per-minute: 1, max-concurrent-requests: 1}";
    let models = "{name: gpt-5.4, alias: fast}, {name: gpt-5.5, alias: slow}";
    let (_rt, addr, server) = serving(&config(access, "codex", &upstream, models)).await;
    let mut client = socket(addr).await;
    let mut errors = Vec::new();
    for model in ["slow", "fast", "fast"] {
        // Every turn here fails: the upstream answers 501.
        errors.push((failed_turn(&mut client, model).await, upstream.requests()));
    }
    let [(model, before), (failed, asked), (full, after)] = &errors[..] else {
        panic!("{errors:?}");
    };
    assert_eq!((&model["status"], *before), (&serde_json::json!(403), 0), "{model}");
    assert_eq!(model["error"]["message"], "API key may not use model slow");
    assert!(*asked > 0 && failed["status"] != 429, "{failed}");
    assert_eq!((&full["status"], after), (&serde_json::json!(429), asked), "{full}");
    assert_eq!(full["error"]["message"], PER_MINUTE);
    let wait = full["headers"]["Retry-After"]
        .as_str()
        .and_then(|wait| wait.parse::<u64>().ok());
    assert!(wait.is_some_and(|wait| (1..=60).contains(&wait)), "{full}");
    server.abort();
}

/// A cooldown is refused on a socket with its wait, as it is over HTTP.
#[tokio::test]
async fn a_websocket_cooldown_refusal_carries_its_retry_after() {
    let limited = Reply::status(429, "application/json", BOOM).header("retry-after", "120");
    let upstream = StreamUpstream::start([limited]).await;
    let models = "{name: up-model, alias: fast}";
    let text = config("{key: held}", "openai-compatibility", &upstream, models);
    let (_rt, addr, server) = serving(&text).await;
    let mut client = socket(addr).await;
    failed_turn(&mut client, "fast").await;
    let cooling = failed_turn(&mut client, "fast").await;
    assert_eq!(cooling["status"], 429, "{cooling}");
    assert_eq!(cooling["error"]["code"], "model_cooldown", "{cooling}");
    let wait = cooling["headers"]["Retry-After"]
        .as_str()
        .and_then(|wait| wait.parse::<u64>().ok());
    assert!(wait.is_some_and(|wait| wait > 0), "{cooling}");
    assert_eq!(upstream.requests(), 1);
    server.abort();
}

const USD: &str = "{key: held, limit: {usd: 1, reset: never}}";

#[tokio::test]
async fn official_image_rate_admits_and_charges_a_dollar_limited_key() {
    let upstream = StreamUpstream::start([Reply::json(
        r#"{"created":5,"data":[{"b64_json":"AAEC"}],"usage":{"input_tokens":7,"input_tokens_details":{"cached_tokens":4},"output_tokens":2,"total_tokens":9}}"#,
    )])
    .await;
    let yaml = config(
        USD,
        "codex",
        &upstream,
        "{name: gpt-image-2.6-flare}, {name: gpt-image-2.6}",
    );
    let (rt, addr, server) = serving(&yaml).await;
    let path = "POST /v1/images/generations";
    let body = r#"{"model":"gpt-image-2.6-flare","prompt":"a cat"}"#;
    let unpriced = answer(addr, "held", path, &body.replace("-flare", "")).await;
    assert_status(&unpriced, 403, "no price");
    let retired = answer(addr, "held", path, &body.replace("2.6-flare", "1.5")).await;
    assert_status(&retired, 400, "is not supported");
    assert!(!retired.contains("Use gpt-image-1.5"), "{retired}");
    assert_eq!(upstream.requests(), 0);
    assert_status(&answer(addr, "held", path, body).await, 200, "AAEC");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/images/generations");
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 80_000);
    server.abort();
}

#[tokio::test]
async fn usd_image_checks_the_main_model_when_the_body_omits_model() {
    let upstream = StreamUpstream::start([]).await;
    let yaml = config(USD, "codex", &upstream, "{name: custom-img, alias: gpt-image-2}");
    let (_rt, addr, server) = serving(&format!(
        "multimedia: {{gpt-image-2-base-model: gpt-zz-unknown}}\nmodel-prices: [{{match: custom-img, input: 1, output: 1}}]\n{yaml}"
    )).await;
    let path = "POST /v1/images/generations";
    let missing = answer(addr, "held", path, r#"{"prompt":"a cat"}"#).await;
    assert_status(&missing, 403, "no price");
    assert_eq!(upstream.requests(), 0);
    answer(addr, "held", path, r#"{"model":"gpt-image-2","prompt":"a cat"}"#).await;
    let sent = upstream.captured();
    assert_eq!(sent[0].path, "/v1/images/generations");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&sent[0].body).unwrap()["model"],
        "custom-img"
    );
    server.abort();
}

async fn cooling(models: &str, router: &str, model: &str) {
    let limited = Reply::status(429, "application/json", BOOM).header("retry-after", "120");
    let upstream = StreamUpstream::start([limited]).await;
    let yaml = config(USD, "openai-compatibility", &upstream, models);
    let (_rt, addr, server) = serving(&format!(
        "model-prices: [{{match: up-priced, input: 1, output: 1}}]\nrouting: {{retry: {{max-retries: 0, max-retry-interval: 0}}}}\n{router}\n{yaml}"
    )).await;
    let body = FAST.replace("fast", model);
    assert_status(&answer(addr, "held", CHAT, &body).await, 429, "");
    let next = answer(addr, "held", CHAT, &body).await;
    assert_status(&next, 429, "model_cooldown");
    assert!(next.to_ascii_lowercase().contains("retry-after:"));
    assert_eq!(upstream.requests(), 1);
    server.abort();
}

#[tokio::test]
async fn usd_router_returns_the_priced_targets_cooldown() {
    cooling(
        "{name: up-priced, alias: good}, {name: up-unpriced, alias: bad}",
        "model-routers: [{name: smart, judge: nobody, models: [good, bad]}]",
        "smart",
    )
    .await;
}

#[tokio::test]
async fn usd_pool_returns_the_priced_aliases_cooldown() {
    cooling(
        "{name: up-unpriced, alias: fast}, {name: up-priced, alias: fast}",
        "",
        "fast",
    )
    .await;
}

#[tokio::test]
async fn usd_payload_override_can_send_a_different_model_than_the_one_charged() {
    let upstream = StreamUpstream::start([Reply::json(REPLY)]).await;
    let yaml = config(USD, "openai-compatibility", &upstream, "{name: cheap}");
    let (rt, addr, server) = serving(&format!(
        "model-prices: [{{match: cheap, input: 1, output: 1}}]\nrequests: {{payload: {{override: [{{models: [{{name: cheap}}], params: {{model: unpriced-big}}}}]}}}}\n{yaml}"
    )).await;
    let got = answer(addr, "held", CHAT, &FAST.replace("fast", "cheap")).await;
    assert_status(&got, 200, "hi");
    let sent: serde_json::Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(sent["model"], "unpriced-big");
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 5_000);
    server.abort();
}

#[tokio::test]
async fn usd_poll_can_read_a_job_after_its_price_is_removed() {
    let upstream = StreamUpstream::start([
        Reply::json(r#"{"request_id":"img_1"}"#),
        Reply::json(r#"{"data":[{"b64_json":"AAEC"}],"usage":{"total_tokens":7}}"#),
    ])
    .await;
    let yaml = config(USD, "xai", &upstream, "{name: grok-imagine-image}");
    let (rt, addr, server) = serving(&format!(
        "model-prices: [{{match: 'grok-*', input: 1, output: 1}}]\n{yaml}"
    ))
    .await;
    let body = r#"{"model":"grok-imagine-image","prompt":"a cat","deferred":true}"#;
    assert_status(
        &answer(addr, "held", "POST /v1/images/generations", body).await,
        200,
        "img_1",
    );
    publish(&rt, &yaml);
    assert_status(&answer(addr, "held", "GET /v1/images/img_1", "").await, 200, "AAEC");
    assert_eq!(upstream.requests(), 2);
    server.abort();
}

#[tokio::test]
async fn usd_price_refusals_return_the_place_in_the_minute() {
    let upstream = StreamUpstream::start([Reply::status(403, "application/json", BOOM)]).await;
    let key = "{key: held, requests-per-minute: 1, limit: {usd: 1, reset: never}}";
    let yaml = config(key, "openai-compatibility", &upstream, "{name: fast}, {name: other}");
    let (_rt, addr, server) = serving(&format!(
        "model-prices: [{{match: fast, input: 1, output: 1}}]\nmodel-routers: [{{name: smart, judge: nobody, models: [other]}}]\n{yaml}"
    )).await;
    for model in ["other", "smart"] {
        assert_status(
            &answer(addr, "held", CHAT, &FAST.replace("fast", model)).await,
            403,
            "no price",
        );
    }
    // A 403 from the upstream, unlike a price refusal, counts.
    assert_status(&answer(addr, "held", CHAT, FAST).await, 403, "boom");
    assert_status(&answer(addr, "held", CHAT, FAST).await, 429, PER_MINUTE);
    assert_eq!(upstream.requests(), 1);
    server.abort();
}
