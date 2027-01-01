//! Recorded Go fixtures: mock exchanges, upstream byte parity and client expectations.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ck_config::Config;
use ck_provider::codec::Operation;
use ck_provider::credential::Credential;
use serde_json::{Value, json};

use super::execution::{Outcome, exchange_run};
use super::meaning::{go_values, meaning, values};
use super::support::Exchange;
use super::support::upstream::{Captured, Reply, StreamUpstream};

/// The fixtures with a Chat, Responses, Anthropic, or Gemini client.
pub(super) const FIXTURES: &[&str] = &[
    "chat-nonstream",
    "chat-stream",
    "responses-nonstream",
    "responses-stream",
    "claude-nonstream",
    "claude-stream",
    "gemini-stream",
    "gemini-nonstream-dimension-usage",
    "chat-stream-trailer-before-content",
    "chat-stream-trailer-after-content",
    "responses-stream-trailer-after-content",
    "chat-nonstream-trailer-credit",
    "chat-nonstream-trailer-internal-invalid",
    "chat-http-429-retry-after",
    "chat-stream-http-500",
    "chat-stream-premature-eof",
    "chat-nonstream-premature-eof",
    "chat-stream-bad-frame-flag",
    "chat-stream-max-tokens",
    "chat-nonstream-content-filter",
    "chat-sensitive-words",
    "responses-apply-patch-legacy",
    "responses-apply-patch-trailer",
    "chat-custom-headers-attrs",
    "responses-stream-ordering",
    "count-tokens",
    "missing-credentials",
    "chat-payload-rules",
    "chat-payload-nan",
    "user-turn-gemini-file-data",
    "user-turn-claude-whitespace-image-stream",
];

pub(super) fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../ck-provider/tests/device_fixtures/devin/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The fixture's credential (`kimi_fixture::credential`), its base URL the local upstream's.
fn credential(fx: &Value, url: &str) -> Credential {
    let metadata = fx["credential"].as_object().cloned().unwrap_or_default();
    let root = std::path::Path::new("/fixture");
    let mut c = if let Some(attrs) = fx["attributes"].as_object() {
        Credential {
            id: "devin-fixture.json".into(),
            provider: "devin".into(),
            source: ck_provider::credential::Source::Runtime,
            disabled: false,
            label: String::new(),
            attributes: attrs
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect(),
            metadata,
            group_prices: None,
            revision: 0,
        }
    } else {
        ck_provider::credentials::from_document(root, &root.join("devin-fixture.json"), metadata)
            .unwrap()
            .unwrap()
    };
    if c.attributes.contains_key("base_url") {
        c.attributes.insert("base_url".into(), url.to_owned());
    } else if c.metadata.contains_key("base_url") {
        c.metadata.insert("base_url".into(), url.into());
    }
    c
}

/// The scripted upstream answers.
fn replies(fx: &Value) -> Vec<Reply> {
    fx["responses"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let body = match r["body_b64"].as_str() {
                Some(b64) if !b64.is_empty() => STANDARD.decode(b64).unwrap(),
                _ => r["body"].as_str().unwrap_or_default().as_bytes().to_vec(),
            };
            let headers: Vec<(String, String)> = r["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
                .collect();
            let content_type = headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
                .map_or("application/connect+proto", |(_, v)| v.as_str());
            let mut reply = Reply::status(r["status"].as_u64().unwrap_or(200) as u16, content_type, body);
            for (n, v) in headers.iter().filter(|(n, _)| !n.eq_ignore_ascii_case("content-type")) {
                reply = reply.header(n, v);
            }
            reply
        })
        .collect()
}

/// Overwrites the bytes of nested protobuf string fields (`path` of field numbers) with `X`
/// (`devin_tests.rs` `mask_proto`), so random values of equal length compare equal.
fn mask_proto(msg: &mut [u8], path: &[u64]) {
    fn varint(b: &[u8]) -> Option<(u64, usize)> {
        let mut v = 0u64;
        for (i, byte) in b.iter().enumerate().take(10) {
            v |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Some((v, i + 1));
            }
        }
        None
    }
    let mut pos = 0;
    while pos < msg.len() {
        let Some((tag, n)) = varint(&msg[pos..]) else { return };
        pos += n;
        let (num, wire) = (tag >> 3, tag & 7);
        let len = match wire {
            0 => match varint(&msg[pos..]) {
                Some((_, n)) => {
                    pos += n;
                    continue;
                }
                None => return,
            },
            1 => 8,
            5 => 4,
            2 => match varint(&msg[pos..]) {
                Some((len, n)) => {
                    pos += n;
                    len as usize
                }
                None => return,
            },
            _ => return,
        };
        let end = pos + len;
        if end > msg.len() {
            return;
        }
        if wire == 2 && num == path[0] {
            if path.len() == 1 {
                msg[pos..end].fill(b'X');
            } else {
                mask_proto(&mut msg[pos..end], &path[1..]);
            }
        }
        pos = end;
    }
}

/// The client protocol of a Go source name.
fn protocol(source: &str) -> &'static str {
    match source {
        "openai" => "chat",
        "claude" => "anthropic",
        "openai-response" => "responses",
        _ => "gemini",
    }
}

/// One fixture: the upstream requests it sent and its outcome.
pub(super) async fn run_fixture(fx: &Value) -> (Vec<Captured>, Outcome) {
    let upstream = StreamUpstream::start(replies(fx)).await;
    let cred = credential(fx, &upstream.url());
    let r = &fx["request"];
    let stream = r["stream"].as_bool().unwrap_or(false);
    let model = r["model"].as_str().unwrap();
    let protocol = protocol(r["source"].as_str().unwrap());
    let route = match protocol {
        "responses" => "/v1/responses",
        "anthropic" => "/v1/messages",
        "gemini" if stream => "/v1beta/models/{model}:streamGenerateContent",
        "gemini" => "/v1beta/models/{model}:generateContent",
        _ => "/v1/chat/completions",
    };
    let mut exchange = Exchange::new(cred, model, route);
    exchange.cfg = Config::parse(r["config"].as_str().unwrap_or_default()).unwrap();
    let body = r["body"].as_str().unwrap().as_bytes();
    let mut headers = http::HeaderMap::new();
    for h in r["headers"].as_array().into_iter().flatten() {
        headers.append(
            http::HeaderName::from_bytes(h[0].as_str().unwrap().as_bytes()).unwrap(),
            h[1].as_str().unwrap().parse().unwrap(),
        );
    }
    // The session the server derives from the client.
    let session = ck_provider::session::extract_session_id(&headers, body, &Default::default());
    exchange.session = (!session.is_empty()).then(|| ck_provider::session::bound_session_identity(&session));
    exchange.headers = headers;
    // Direct executor fixtures carry the stream choice separately from the JSON body.
    exchange.streaming = Some(stream);
    let operation = if r["count"].as_bool() == Some(true) {
        Operation::CountTokens
    } else {
        Operation::Generate
    };
    let outcome = if operation == Operation::CountTokens {
        // The Go unit invoked the executor directly with a Chat body; the HTTP count route
        // takes an Anthropic body. In either case Devin has no upstream count endpoint.
        exchange.route = "/v1/messages/count_tokens".into();
        let body = json!({"model": model, "messages": [{"role":"user", "content":"count"}]});
        exchange_run(&exchange, "anthropic", operation, false, body.to_string().as_bytes()).await
    } else if protocol == "anthropic" && serde_json::from_slice::<Value>(body).unwrap()["model"].is_null() {
        // A direct executor fixture gets its model separately; Messages ingress requires it.
        let mut body: Value = serde_json::from_slice(body).unwrap();
        body["model"] = json!(model);
        exchange_run(&exchange, protocol, operation, stream, body.to_string().as_bytes()).await
    } else {
        exchange_run(&exchange, protocol, operation, stream, body).await
    };
    (upstream.captured(), outcome)
}

/// The recorded upstream requests against ours: method, target, the Go headers by value
/// (`Sentry-Trace` random, `Content-Length` platform-dependent through `runtime.GOOS`) and the
/// `GetChatMessage` frame byte for byte with its random field masked.
fn check_upstream(name: &str, fx: &Value, rust: &[Captured]) {
    let go = fx["upstream"].as_array().cloned().unwrap_or_default();
    assert_eq!(rust.len(), go.len(), "{name}: upstream request count");
    let linux = cfg!(target_os = "linux");
    let custom_trace = fx["attributes"]["header:Sentry-Trace"].is_string();
    let trace = regex::Regex::new("^[0-9a-f]{32}-[0-9a-f]{16}-1$").unwrap();
    for (r, g) in rust.iter().zip(&go) {
        assert_eq!(r.method, g["method"].as_str().unwrap(), "{name}");
        assert_eq!(r.path, g["target"].as_str().unwrap(), "{name}");
        let gh: Vec<(String, String)> = g["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
            .collect();
        assert_eq!(
            r.headers.len(),
            gh.len(),
            "{name}: header count {:?} vs {gh:?}",
            r.headers
        );
        for (n, gv) in &gh {
            let rv = r.header(n).unwrap_or_else(|| panic!("{name}: header {n} missing"));
            match n.as_str() {
                "Host" => {}
                "Sentry-Trace" if !custom_trace => assert!(trace.is_match(rv), "{name}: sentry trace {rv}"),
                "Content-Length" if !linux => {}
                _ => assert_eq!(rv, gv, "{name}: header {n}"),
            }
        }
        let gb = match g["body_b64"].as_str() {
            Some(b64) => STANDARD.decode(b64).unwrap(),
            None => g["body"].as_str().unwrap_or_default().as_bytes().to_vec(),
        };
        if linux {
            let (mut rb, mut gb) = (r.body.clone(), gb);
            for body in [&mut rb, &mut gb] {
                assert_eq!(&body[..1], &[0], "{name}: data frame");
                mask_proto(&mut body[5..], &[3, 1]);
            }
            assert_eq!(
                STANDARD.encode(&rb),
                STANDARD.encode(&gb),
                "{name}: GetChatMessage frame"
            );
        }
    }
}

/// The Go failure (`err_status` -1 is Go's plain error, which the server answers with 500).
fn go_error(fx: &Value) -> Option<(u16, String)> {
    let down = &fx["downstream"];
    let status = down["err_status"].as_i64()?;
    let status = if status == -1 { 500 } else { status as u16 };
    let body = down["stream_err"]
        .as_str()
        .or(down["err_body"].as_str())
        .unwrap_or_default()
        .to_owned();
    Some((status, body))
}

/// The Devin fixtures answered differently here, with the reason.
const CHANGED: &[(&str, &str)] = &[(
    "count-tokens",
    "Go answered a local length estimate; there is no local count here, so a destination \
     without a counting endpoint refuses (`local_count_refused`)",
)];

pub(super) async fn check_fixture(name: &str) {
    let fx = fixture(name);
    let (captured, outcome) = run_fixture(&fx).await;
    if name == "count-tokens" {
        let refused = ck_provider::pipeline::local_count_refused();
        let error = outcome.error.expect("count refused");
        assert_eq!((error.status, &error.body), (refused.status, &refused.body), "{name}");
        assert!(captured.is_empty(), "{name}: no upstream call");
        assert!(CHANGED.iter().any(|(n, _)| *n == name));
        return;
    }
    check_upstream(name, &fx, &captured);
    let error = outcome
        .error
        .as_ref()
        .map(|e| (e.status, String::from_utf8_lossy(&e.body).into_owned()));
    let mut expected_error = go_error(&fx);
    if name == "user-turn-claude-whitespace-image-stream" {
        assert_eq!(
            expected_error.as_ref().map(|(s, b)| (*s, b.as_str())),
            Some((400, "unsupported content part: image"))
        );
        expected_error = Some((400, "fence: unsupported request semantics".into()));
    }
    assert_eq!(error, expected_error, "{name}: failure");
    if let (Some(e), Some(secs)) = (&outcome.error, fx["extra"]["retry_after_secs"].as_f64()) {
        assert_eq!(e.retry_after, Some(Duration::from_secs_f64(secs)), "{name}: retry hint");
    }
    assert_client_meaning(name, &fx, &outcome);
    match name {
        "chat-nonstream" | "chat-stream" | "responses-nonstream" | "responses-stream" | "gemini-stream" => {
            let usage = outcome.usage.expect("the attempt publishes usage");
            assert_eq!(
                (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                (Some(16), Some(7), Some(23)),
                "{name}"
            );
        }
        "gemini-nonstream-dimension-usage" => {
            let usage = outcome.usage.expect("the attempt publishes dimension usage");
            assert_eq!(
                (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                (Some(46), Some(9), Some(55))
            );
        }
        _ => {}
    }
}

fn assert_client_meaning(name: &str, fx: &Value, outcome: &Outcome) {
    let got = meaning(&values(&outcome.output));
    let mut want = meaning(&go_values(fx));
    if name.starts_with("chat-") && want["usage"]["prompt_tokens"] == 16 {
        // Connect reports the cache write, which Go's translator left out for Chat.
        want["usage"]["prompt_tokens_details"]["cache_write_tokens"] = json!(2);
    }
    match name {
        "chat-nonstream" => {
            // The canonical Chat renderer preserves text alongside a tool call. The old
            // Interactions pair cleared it; see CHAT_TEXT in the response goldens.
            assert_eq!(want["text"], "");
            want["text"] = json!("Answer: Done.");
        }
        "claude-stream" => {
            assert!(want["usage"].get("cache_read_input_tokens").is_none());
            want["usage"]["cache_read_input_tokens"] = json!(0);
        }
        "gemini-stream" | "gemini-nonstream-dimension-usage" => {
            // Go synthesized a TEXT dimension from the aggregate input count.
            let usage = want["usage"].as_object_mut().unwrap();
            let text = usage.remove("promptTokensDetails").unwrap();
            assert_eq!(
                text,
                json!([{"modality":"TEXT", "tokenCount":usage["promptTokenCount"]}])
            );
            if name == "gemini-stream" {
                // Go's translator emitted duplicate empty calls; the Connect frame
                // actually reports the single argument JSON below (as for all other clients).
                let old = json!({"id":"call_1","name":"get_weather","arguments":{}});
                assert_eq!(want["tools"], json!([old, old]));
                want["tools"] = json!([{"id":"call_1","name":"get_weather","arguments":{"city":"Paris"}}]);
            }
        }
        "responses-nonstream" | "responses-stream" | "responses-stream-ordering" => {
            // Canonical counters keep the cache write reported by Connect and expose the
            // uncached input. No reasoning-specific count was reported in these fixtures.
            let task = &mut want["usage"];
            assert_eq!(task["output_tokens_details"], json!({"reasoning_tokens":0}));
            task.as_object_mut().unwrap().remove("output_tokens_details");
            let (uncached, writes) = if name == "responses-stream-ordering" {
                (3, 0)
            } else {
                (11, 2)
            };
            task["input_uncached_tokens"] = json!(uncached);
            task["input_tokens_details"]["cache_write_tokens"] = json!(writes);
        }
        "chat-stream-max-tokens" | "chat-nonstream-content-filter" => {
            assert_eq!(
                want["usage"],
                json!({"prompt_tokens":0,"completion_tokens":0,"prompt_tokens_details":{"cached_tokens":0}})
            );
            want["usage"] = Value::Null;
            assert!(outcome.usage.is_none(), "{name}: Connect reported no usage");
        }
        _ => {}
    }
    assert_eq!(got, want, "{name}: client output\n{}", outcome.output);
}
