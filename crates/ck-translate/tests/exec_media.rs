//! Images, speech and video jobs under the execution contract, against a local upstream: the
//! request each provider receives in its official shape, the answer as canonical records with
//! its usage read once in its own scope, refusals before any send, and failures.

#[path = "exec_media/harness.rs"]
mod harness;
#[path = "exec_media/jobs.rs"]
mod jobs;
#[path = "exec_media/request_shape.rs"]
mod request_shape;
mod support;

use harness::{
    Ask, EDIT, GENERATE, Provider, SPEECH, VIDEO, ask, codex_tool_events, decoded, exchange, foreign, job, run, run_as,
    run_on, sent_body, usages,
};

use ck_provider::codec::document::Document;
use ck_provider::codec::event::Direction;
use ck_provider::codec::media::Registry;
use ck_provider::codec::{self, ClientCapability, Media, Operation, RequestFence, RequestView, ResponseEgress};
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;
use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::openai_compat::OpenAICompatExecutor;
use ck_provider::pipeline;
use ck_provider::types::Execute;
use ck_provider::xai::XaiExecutor;
use ck_stream::{Read, Terminal, Writer};
use ck_translate::audio;
use serde_json::{Value, json};
use support::upstream::{Captured, Reply, StreamUpstream};
use support::{Exchange, Streams, credential, identity};

const IMAGES_JSON: &str = r#"{"created":5,"data":[{"b64_json":"AAEC","revised_prompt":"a cat"}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}"#;
const XAI_IMAGES_JSON: &str =
    r#"{"data":[{"b64_json":"AAEC","mime_type":"image/jpeg"}],"usage":{"cost_in_usd_ticks":700000000}}"#;

/// Every provider puts the request on the wire in its official shape: the endpoint, the
/// method, the upstream model the route resolved, and the members the destination defines.
#[tokio::test]
async fn media_requests_reach_the_upstream_in_the_official_shape() {
    for (name, provider, model, ask, reply, method, path, members, headers) in request_shape::cases() {
        let upstream = StreamUpstream::start([reply]).await;
        let streams = Streams::new();
        let mut exchange = exchange(provider, &upstream, model);
        for name in ["idempotency-key", "x-idempotency-key"] {
            exchange.headers.insert(name, http::HeaderValue::from_static("idem-1"));
        }
        exchange
            .headers
            .insert("user-agent", http::HeaderValue::from_static("client-ua/1"));
        exchange.derived_session = Some("ctx:v1:0123456789abcdef".into());
        let mut held = decoded(&streams, ask);
        let (outcome, _, terminal, _) = run(provider, &streams, &exchange, &mut held, ask).await.unwrap();
        outcome.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(terminal, Some(Terminal::Done), "{name}");
        let sent = upstream.captured();
        assert_eq!(sent.len(), 1, "{name}");
        assert_eq!(
            (sent[0].method.as_str(), sent[0].path.as_str()),
            (method, path),
            "{name}"
        );
        let bearer = format!("Bearer {}", provider.token());
        assert_eq!(sent[0].header("authorization"), Some(bearer.as_str()), "{name}");
        for (header, value) in headers {
            match value {
                Some(value) => assert_eq!(sent[0].header(header), Some(*value), "{name}: {header}"),
                None => assert_ne!(
                    sent[0].header(header),
                    exchange.headers.get(*header).and_then(|v| v.to_str().ok()),
                    "{name}: {header}"
                ),
            }
        }
        if members.is_null() {
            assert!(sent[0].body.is_empty(), "{name}: a poll sends no body");
            continue;
        }
        let body = sent_body(&sent[0]);
        for (key, value) in members.as_object().unwrap() {
            assert_eq!(&body[key], value, "{name}: member {key}");
        }
        if matches!(
            provider,
            Provider::Codex | Provider::CodexRules | Provider::CodexLogin | Provider::CodexSiwc
        ) {
            assert!(body["prompt_cache_key"].is_string(), "{name}: the session's cache key");
        }
    }
}

/// The answer becomes canonical records through the media codec: usage is published once, in
/// its own scope, before the result, and never invented where the body reports none.
#[tokio::test]
async fn media_answers_become_canonical_records_with_scoped_usage() {
    // (name, provider, model, request, reply, the result's record kind, usage (scope, final, counts))
    type Usage = (Option<&'static str>, bool, Value);
    type Case = (
        &'static str,
        Provider,
        &'static str,
        Ask,
        Reply,
        &'static str,
        Vec<Usage>,
    );
    let polled = |status: &str, usage: Option<Value>| {
        let mut body = json!({"request_id":"vid_1","status":status});
        if let Some(usage) = usage {
            body["usage"] = usage;
        }
        Reply::json(body.to_string())
    };
    let poll = job(Media::VideoRetrieve, "", "vid_1");
    let cost = json!({"cost_in_usd_ticks":500,"input_tokens":3});
    let cases: Vec<Case> = vec![
        (
            "OpenAI-compatible buffered images",
            Provider::Compat,
            "up-image",
            ask(Media::ImageGenerate, GENERATE),
            Reply::json(IMAGES_JSON),
            "operation",
            vec![(None, true, json!({"input_tokens":3,"output_tokens":4,"total_tokens":7}))],
        ),
        (
            "Codex image tool: the model's usage and the tool's",
            Provider::Codex,
            "gpt-5",
            ask(Media::ImageGenerate, GENERATE),
            Reply::sse(codex_tool_events()),
            "operation",
            vec![
                (
                    None,
                    true,
                    json!({"input_tokens":5,"output_tokens":6,"total_tokens":11}),
                ),
                (
                    Some("tool:gpt-image-2"),
                    true,
                    json!({"input_tokens":50,"output_tokens":1056,"total_tokens":1106}),
                ),
            ],
        ),
        (
            "xAI images keep the cost in native usage",
            Provider::Xai,
            "grok-imagine-image",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat"}"#),
            Reply::json(XAI_IMAGES_JSON),
            "operation",
            vec![(None, true, json!({}))],
        ),
        (
            "speech reports no usage, so none is published",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::ok("audio/wav", &b"RIFF\0\0"[..]),
            "media.end",
            vec![],
        ),
        (
            "an accepted video job has no usage",
            Provider::Xai,
            "grok-imagine-video",
            ask(Media::VideoCreate, VIDEO),
            Reply::json(r#"{"request_id":"vid_1"}"#),
            "operation",
            vec![],
        ),
        (
            "a pending poll without usage carries none",
            Provider::Xai,
            "grok-imagine-video",
            poll,
            polled("pending", None),
            "operation",
            vec![],
        ),
        (
            "a pending poll's reported usage is not final",
            Provider::Xai,
            "grok-imagine-video",
            poll,
            polled("pending", Some(cost.clone())),
            "operation",
            vec![(Some("job:vid_1"), false, json!({"input_tokens":3}))],
        ),
        (
            "a finished job's usage is final in the job scope",
            Provider::Xai,
            "grok-imagine-video",
            poll,
            polled("done", Some(cost.clone())),
            "operation",
            vec![(Some("job:vid_1"), true, json!({"input_tokens":3}))],
        ),
    ];
    for (name, provider, model, ask, reply, result, expected) in cases {
        let upstream = StreamUpstream::start([reply]).await;
        let streams = Streams::new();
        let exchange = exchange(provider, &upstream, model);
        let mut held = decoded(&streams, ask);
        let (outcome, records, terminal, _) = run(provider, &streams, &exchange, &mut held, ask).await.unwrap();
        outcome.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(terminal, Some(Terminal::Done), "{name}");
        let kinds: Vec<_> = records.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(kinds.first(), Some(&"response.start"), "{name}: {kinds:?}");
        assert_eq!(kinds.last(), Some(&"done"), "{name}: {kinds:?}");
        let at = kinds
            .iter()
            .position(|k| *k == result)
            .unwrap_or_else(|| panic!("{name}: {kinds:?}"));
        let usage = usages(&records);
        assert_eq!(usage.len(), expected.len(), "{name}: {kinds:?}");
        for (record, (scope, last, counts)) in usage.iter().zip(&expected) {
            assert_eq!(record["scope"].as_str(), *scope, "{name}");
            assert_eq!(record["usage"]["final"], *last, "{name}");
            for (key, value) in counts.as_object().unwrap() {
                assert_eq!(&record["usage"][key], value, "{name}: {key}");
            }
            assert!(record["usage"]["native"]["value"].is_object(), "{name}");
        }
        let first_usage = kinds.iter().position(|k| *k == "usage");
        assert!(first_usage.is_none_or(|u| u < at), "{name}: usage precedes the result");
        if provider == Provider::Xai && ask.op == Media::ImageGenerate {
            assert_eq!(
                usage[0]["usage"]["native"]["value"]["cost_in_usd_ticks"], 700000000,
                "{name}"
            );
        }
        if ask.op == Media::VideoRetrieve && !expected.is_empty() {
            assert_eq!(usage[0]["usage"]["native"]["value"]["cost_in_usd_ticks"], 500, "{name}");
        }
    }
}

/// The speech answer reaches the client byte for byte, with the upstream's media type when it
/// names audio and the requested format's own when it names none.
#[tokio::test]
async fn speech_audio_passes_through_byte_exact() {
    let audio_bytes: Vec<u8> = (0..=255u8).cycle().take(120_000).collect();
    // (upstream Content-Type, request, client media type)
    let cases = [
        ("audio/wav; rate=24000", SPEECH, "audio/wav; rate=24000"),
        (" Application/JSON ; charset=utf-8", SPEECH, "audio/wav"),
        (
            "text/plain",
            r#"{"model":"tts-1","input":"hello","voice":"alloy","response_format":"pcm"}"#,
            "audio/pcm",
        ),
        (
            "application/octet-stream",
            r#"{"model":"tts-1","input":"hello","voice":"alloy"}"#,
            "audio/mpeg",
        ),
    ];
    for (upstream_type, request, expected) in cases {
        let upstream = StreamUpstream::start([Reply::ok(upstream_type, audio_bytes.clone())]).await;
        let streams = Streams::new();
        let exchange = exchange(Provider::Xai, &upstream, "grok-tts");
        let ask = ask(Media::Speech, request);
        let mut held = decoded(&streams, ask);
        let (outcome, records, _, mut stream) = run(Provider::Xai, &streams, &exchange, &mut held, ask).await.unwrap();
        outcome.unwrap();
        assert!(usages(&records).is_empty(), "{upstream_type}");
        let id = stream.id();
        let mut egress = audio::Egress::new(&stream, Some(identity(Direction::Response)));
        let mut out = Vec::new();
        let mut reader = streams.reader(id);
        while let Some(read) = reader.next().await {
            if let Read::Record(lease) = read {
                egress
                    .advance(&mut stream, lease, |bytes| {
                        let mut at = 0;
                        while at < bytes.len() {
                            let chunk = bytes.chunk(at).unwrap();
                            out.extend_from_slice(chunk);
                            at += chunk.len();
                        }
                        Ok(())
                    })
                    .unwrap();
            }
        }
        egress.finish().unwrap();
        assert_eq!(out, audio_bytes, "{upstream_type}");
        let mime = egress.content_type().unwrap().map(|(doc, node)| {
            let mut chars = doc.chars(node).unwrap();
            let mut s = String::new();
            while let Some(c) = chars.next_scalar().unwrap() {
                s.push(c);
            }
            s
        });
        assert_eq!(mime.as_deref(), Some(expected), "{upstream_type}");
    }
}

/// A request the destination cannot express, or a fence that is not this destination's, is
/// refused before any byte is sent.
#[tokio::test]
async fn refused_media_requests_send_nothing() {
    // (name, provider, model, request, client fence only)
    type Case = (&'static str, Provider, &'static str, Ask, bool);
    let cases: Vec<Case> = vec![
        (
            "xAI has no image quality control",
            Provider::Xai,
            "grok-imagine-image",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat","quality":"high"}"#),
            false,
        ),
        (
            "xAI speech has no instructions",
            Provider::Xai,
            "grok-tts",
            ask(
                Media::Speech,
                r#"{"model":"tts-1","input":"hi","voice":"alloy","instructions":"calm"}"#,
            ),
            false,
        ),
        (
            "the image tool makes one image per call",
            Provider::Codex,
            "gpt-5",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat","n":2}"#),
            false,
        ),
        (
            "OpenAI-compatible relays have no aspect ratio",
            Provider::Compat,
            "up-image",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat","aspect_ratio":"16:9"}"#),
            false,
        ),
        (
            "OpenAI-compatible relays serve no speech",
            Provider::Compat,
            "up-image",
            ask(Media::Speech, SPEECH),
            false,
        ),
        (
            "Codex serves no video",
            Provider::Codex,
            "gpt-5",
            ask(Media::VideoCreate, VIDEO),
            false,
        ),
        (
            "xAI video content has no variant",
            Provider::Xai,
            "grok-imagine-video",
            job(Media::VideoContent, r#"{"variant":"thumbnail"}"#, "vid_1"),
            false,
        ),
        (
            "xAI video edits have no duration",
            Provider::Xai,
            "grok-imagine-video",
            job(
                Media::VideoEdit,
                r#"{"prompt":"slower","duration":5,"video":{"url":"https://v.x/a.mp4"}}"#,
                "vid_1",
            ),
            false,
        ),
        (
            "an edit view over a generation body",
            Provider::Compat,
            "up-image",
            Ask {
                claimed: Some(Media::ImageEdit),
                ..ask(Media::ImageGenerate, GENERATE)
            },
            false,
        ),
        (
            "a client-only fence authorizes no upload",
            Provider::Xai,
            "grok-imagine-image",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat"}"#),
            true,
        ),
        (
            "a client-only fence authorizes no Codex upload",
            Provider::Codex,
            "gpt-image-2",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat"}"#),
            true,
        ),
    ];
    for (name, provider, model, ask, client_only) in cases {
        let upstream = StreamUpstream::start([Reply::json(IMAGES_JSON)]).await;
        let streams = Streams::new();
        let exchange = exchange(provider, &upstream, model);
        let mut held = decoded(&streams, ask);
        match run_as(provider, &streams, &exchange, &mut held, ask, client_only).await {
            Err(error) => assert!(!client_only, "{name}: refused at the fence: {error:?}"),
            Ok((outcome, records, _, _)) => {
                assert!(client_only, "{name}: the fence admitted it");
                assert!(outcome.is_err(), "{name}");
                assert!(records.iter().all(|(k, _)| k != "operation"), "{name}");
            }
        }
        assert_eq!(upstream.requests(), 0, "{name}");
    }
}

#[tokio::test]
async fn codex_sign_in_refuses_multiple_images_before_sending() {
    let upstream = StreamUpstream::start([Reply::sse(codex_tool_events())]).await;
    let streams = Streams::new();
    let provider = Provider::CodexLogin;
    let exchange = exchange(provider, &upstream, "gpt-image-2");
    let ask = ask(
        Media::ImageGenerate,
        r#"{"model":"gpt-image-2","prompt":"a cat","n":2}"#,
    );
    let mut held = decoded(&streams, ask);
    assert!(matches!(
        run(provider, &streams, &exchange, &mut held, ask).await,
        Err(codec::Error::Unsupported)
    ));
    assert_eq!(upstream.requests(), 0);
}

/// An upstream refusal is the attempt's failure, scoped for failover, with nothing published;
/// a cut or malformed answer ends in one error and no result or usage.
#[tokio::test]
async fn media_failures_publish_no_result() {
    // (name, provider, model, request, reply, the refusal's scope and whether it keeps the
    // upstream headers; an explicit request fault carries none, so it neither rotates nor cools)
    type Case = (
        &'static str,
        Provider,
        &'static str,
        Ask,
        Reply,
        Option<(FailureScope, bool)>,
    );
    let cases: Vec<Case> = vec![
        (
            "a rate-limited image request fails over",
            Provider::Compat,
            "up-image",
            ask(Media::ImageGenerate, GENERATE),
            Reply::status(429, "application/json", r#"{"error":{"message":"slow down"}}"#),
            Some((FailureScope::Model, true)),
        ),
        (
            "an unknown voice is the request's fault",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(404, "application/json", r#"{"error":"voice not found"}"#),
            Some((FailureScope::Request, false)),
        ),
        (
            "a missing speech model is left to the upstream classification",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(404, "application/json", r#"{"error":"model_not_found"}"#),
            Some((FailureScope::Request, true)),
        ),
        (
            "a speech model refused in the error message is left to the upstream classification",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(
                404,
                "application/json",
                r#"{"error":{"message":"Unsupported model: grok-tts"}}"#,
            ),
            Some((FailureScope::Request, true)),
        ),
        (
            "a speech model refused in a plain-text body is left to the upstream classification",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(404, "text/plain", "model is not available"),
            Some((FailureScope::Request, true)),
        ),
        (
            "a speech model refused by its error code is left to the upstream classification",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(
                404,
                "application/json",
                r#"{"error":{"code":"model_not_found","message":"The model grok-tts does not exist"}}"#,
            ),
            Some((FailureScope::Request, true)),
        ),
        (
            "a speech model refused by its top-level code is left to the upstream classification",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(
                404,
                "application/json",
                r#"{"code":"model_not_found","error":"model unavailable"}"#,
            ),
            Some((FailureScope::Request, true)),
        ),
        (
            "a speech model the account cannot use is left to the upstream classification",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::status(
                404,
                "application/json",
                r#"{"error":"The model grok-tts is not available for your account"}"#,
            ),
            Some((FailureScope::Request, true)),
        ),
        (
            "a job this process never created is refused before anything is sent",
            Provider::Xai,
            "grok-imagine-video",
            foreign(Media::VideoRetrieve, "vid_404"),
            Reply::status(404, "application/json", r#"{"error":"not found"}"#),
            Some((FailureScope::Request, false)),
        ),
        (
            "a cut image body publishes no image",
            Provider::Xai,
            "grok-imagine-image",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat"}"#),
            Reply::json(XAI_IMAGES_JSON).short_by(10),
            None,
        ),
        (
            "a malformed job publishes no job and no usage",
            Provider::Xai,
            "grok-imagine-video",
            job(Media::VideoRetrieve, "", "vid_1"),
            Reply::json(r#"{"status":"done","usage":{"cost_in_usd_ticks":5}"#),
            None,
        ),
    ];
    for (name, provider, model, ask, reply, refused) in cases {
        let upstream = StreamUpstream::start([reply]).await;
        let streams = Streams::new();
        let exchange = exchange(provider, &upstream, model);
        let mut held = decoded(&streams, ask);
        let (outcome, records, terminal, _) = run(provider, &streams, &exchange, &mut held, ask).await.unwrap();
        let error = outcome.expect_err(name);
        match refused {
            Some((scope, headers)) => {
                assert_eq!(error.scope, scope, "{name}: {error:?}");
                assert_eq!(!error.headers.is_empty(), headers, "{name}: {error:?}");
                assert!(records.is_empty(), "{name}: a refused attempt leaves its stream empty");
            }
            None => {
                let kinds: Vec<_> = records.iter().map(|(k, _)| k.as_str()).collect();
                assert!(
                    !kinds.iter().any(|k| matches!(*k, "operation" | "usage")),
                    "{name}: {kinds:?}"
                );
                assert_eq!(kinds.iter().filter(|k| **k == "error").count(), 1, "{name}: {kinds:?}");
                assert_ne!(terminal, Some(Terminal::Done), "{name}");
            }
        }
        // A poll of a job never created here is refused before it is sent.
        let foreign = ask.job.is_some() && !ask.created;
        assert_eq!(upstream.requests(), usize::from(!foreign), "{name}");
    }
}
