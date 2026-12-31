//! Failover, cooldown and delivery behaviour of the routes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::response::IntoResponse as _;
use serde_json::{Value, json};

use super::par_http2::*;
use crate::*;

fn chat(stream: bool) -> String {
    format!(r#"{{"model":"{MODEL}","stream":{stream},"max_tokens":5,"messages":[{{"role":"user","content":"x"}}]}}"#)
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_server_error_fails_over_and_a_request_fault_does_not() {
    let bad = r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad input"}}"#;
    for (first, status, keys) in [
        ("fake-fail", 200, &["fake-fail", "fake-ok"][..]),
        ("fake-bad", 400, &["fake-bad"][..]),
    ] {
        let up = upstream(move |sent, _| match sent.key.as_str() {
            "fake-fail" => json_reply(500, "boom"),
            "fake-bad" => json_reply(400, bad),
            _ => answer(&sent.body),
        })
        .await;
        let service = serve(&claude(&up.url, &[first, "fake-ok"]), 1000);
        let got = post(&service, "/v1/chat/completions", &chat(false)).await;
        assert_eq!(got.status, status, "{}", got.text);
        assert_eq!(up.keys(), keys, "{first}");
        if status == 200 {
            assert_eq!(got.json()["choices"][0]["message"]["content"], "hi", "{}", got.text);
        } else {
            let error = openai_error(&got);
            assert_eq!(error["error"]["type"], "invalid_request_error");
            assert!(got.text.contains("bad input"), "{}", got.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_quota_429_cools_the_only_credential() {
    let up = upstream(|_, _| quota_reply()).await;
    let service = serve(&claude(&up.url, &["fake-quota"]), 1000);
    let got = post(&service, "/v1/chat/completions", &chat(false)).await;
    assert_eq!(got.status, 429, "{}", got.text);
    let first: u64 = got.header("retry-after").parse().unwrap();
    assert!(got.text.contains("slow down"), "{}", got.text);

    let got = post(&service, "/v1/chat/completions", &chat(false)).await;
    assert_eq!(got.status, 429, "{}", got.text);
    let retry: u64 = got.header("retry-after").parse().unwrap();
    assert!(retry >= 30 && first >= retry, "{first} {retry}");
    let cooldown = openai_error(&got)["error"].clone();
    assert_eq!(cooldown["type"], "rate_limit_error", "{}", got.text);
    assert_eq!(cooldown["code"], "model_cooldown", "{}", got.text);
    assert_eq!(cooldown["provider"], "claude", "{}", got.text);
    assert_eq!(
        cooldown["last_upstream_error"], "rate_limit_error: slow down",
        "{}",
        got.text
    );
    assert!(
        cooldown["reset_seconds"].is_u64() && cooldown["reset_time"].is_string(),
        "{}",
        got.text
    );

    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 429, "{}", got.text);
    let error = claude_error(&got, "rate_limit_error");
    assert!(
        error["error"]["message"].as_str().unwrap().contains("slow down"),
        "{}",
        got.text
    );
    assert_eq!(up.sent().len(), 1, "a cooling credential is not retried");
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_request_waits_for_the_cooldown_in_a_retry_round() {
    let up = upstream(|sent, n| {
        if n < 2 {
            json_reply(500, "scripted failure")
        } else {
            answer(&sent.body)
        }
    })
    .await;
    let retry = "  retry:\n    request-retry: 1\n    max-retry-interval: 3\n  cooldown:\n    transient-error-cooldown-seconds: 1\napi-keys:";
    let tail = claude(&up.url, &["fake-a"]).replace("api-keys:", retry);
    let service = serve(&tail, 1000);
    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 500, "{}", got.text);
    assert_eq!(up.sent().len(), 2, "two rounds");
    let started = Instant::now();
    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(got.json()["content"][0]["text"], "hi", "{}", got.text);
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "it waited for the cooldown"
    );
    assert_eq!(up.sent().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_an_empty_stream_fails_over_and_alone_is_a_502() {
    let script = |sent: &Sent, _: usize| match sent.key.as_str() {
        "fake-empty" => event_stream(""),
        _ => answer(&sent.body),
    };
    let up = upstream(script).await;
    let service = serve(&claude(&up.url, &["fake-empty", "fake-ok"]), 1000);
    let got = post(&service, "/v1/messages", &chat(true)).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert!(got.text.contains(r#""text":"hi""#), "{}", got.text);
    assert!(got.text.contains("event: message_stop"), "{}", got.text);
    assert!(!got.text.contains("event: error"), "{}", got.text);
    assert_eq!(up.keys(), ["fake-empty", "fake-ok"]);
    let lines = attempts(&service, 2);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(number(&lines[1], "status"), 200, "{lines:?}");
    assert_ne!(
        number(&lines[0], "status"),
        200,
        "the empty stream is a failed attempt: {lines:?}"
    );

    let up = upstream(script).await;
    let service = serve(&claude(&up.url, &["fake-empty"]), 1000);
    let got = post(&service, "/v1/messages", &chat(true)).await;
    assert_eq!(got.status, 502, "{}", got.text);
    let error = claude_error(&got, "api_error");
    assert_eq!(error["error"]["message"], "Bad Gateway", "{}", got.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_stream_broken_before_its_first_byte_moves_on() {
    let body = format!(r#"{{"model":"{MODEL}","stream":true,"max_output_tokens":5,"input":"x"}}"#);
    for (keys, status, calls) in [(&["fake-break", "fake-ok"][..], 200, 2), (&["fake-break"][..], 500, 1)] {
        let up = upstream(|sent, _| match sent.key.as_str() {
            "fake-break" => broken(0),
            _ => answer(&sent.body),
        })
        .await;
        let service = serve(&claude(&up.url, keys), 1000);
        let got = post(&service, "/v1/responses", &body).await;
        assert_eq!(got.status, status, "{}", got.text);
        assert_eq!(up.sent().len(), calls, "{keys:?}");
        if status == 200 {
            assert!(got.text.contains("event: response.completed"), "{}", got.text);
            assert!(got.text.contains(r#""delta":"hi""#), "{}", got.text);
            assert!(!got.text.contains("event: error"), "{}", got.text);
            assert_eq!(up.keys(), keys);
        } else {
            openai_error(&got);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_mid_stream_failure_ends_with_an_error_frame() {
    let up = upstream(|_, _| broken(3)).await;
    let service = serve(&claude(&up.url, &["fake-break"]), 1000);
    let got = post(&service, "/v1/chat/completions", &chat(true)).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert!(got.text.contains(r#""content":"hi""#), "{}", got.text);
    let last = got.text.trim_end().rsplit("\n\n").next().unwrap();
    assert!(last.starts_with(r#"data: {"error":{"#), "{}", got.text);
    assert!(!got.text.contains("[DONE]"), "the error replaces [DONE]: {}", got.text);
}

/// The first turn of a `previous_response_id` conversation; returns the issued id.
async fn first_turn(service: &Service, model: &str) -> String {
    let body = format!(r#"{{"model":"{model}","max_output_tokens":5,"input":"first question"}}"#);
    let got = read(post_request(service, "/v1/responses", &body).header("X-Ck-Stream-Cursor", "v1.b.0")).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert!(!got.header("x-ck-stream-id").is_empty());
    let reply = got.json();
    assert_eq!(reply["model"], model, "{}", got.text);
    let id = reply["id"].as_str().unwrap().to_owned();
    assert!(
        id.starts_with("resp_") && id.len() == 37,
        "an issued id, not the upstream's: {id}"
    );
    id
}

/// The next turn: the client's answer is a new turn of `model`, and the upstream that served
/// it got the stored conversation.
async fn next_turn(service: &Service, up: &Upstream, id: &str, model: &str, stream: bool) -> Sent {
    up.clear();
    let body = format!(
        r#"{{"model":"{model}","max_output_tokens":5,"stream":{stream},"previous_response_id":"{id}","input":"second"}}"#
    );
    let got = post(service, "/v1/responses", &body).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert!(
        !got.text.contains(&format!(r#""id":"{id}""#)),
        "the new turn has its own id: {}",
        got.text
    );
    assert!(
        got.text.contains(&format!(r#""previous_response_id":"{id}""#)),
        "{}",
        got.text
    );
    assert!(got.text.contains(&format!(r#""model":"{model}""#)), "{}", got.text);
    assert!(got.text.contains("hi"), "{}", got.text);
    let last = up.sent().pop().unwrap();
    let sent = last.body.to_string();
    for part in ["first question", r#""hi""#, "second"] {
        assert!(sent.contains(part), "{part} is resent: {sent}");
    }
    assert!(!sent.contains("previous_response_id"), "{sent}");
    last
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_continuation_resends_the_stored_turn() {
    let plain = format!("            - name: {MODEL}\n");
    let aliased = format!("{plain}              alias: friendly\n              force-mapping: true\n");
    for (first, next, stream) in [
        (MODEL, MODEL, false),
        (MODEL, MODEL, true),
        ("friendly", "friendly", false),
        (MODEL, "friendly", true),
    ] {
        let up = upstream(|sent, _| match sent.key.as_str() {
            "fake-fail" => json_reply(500, "boom"),
            _ => answer(&sent.body),
        })
        .await;
        let entries = [
            ("fake-fail", plain.clone()),
            ("fake-ok", plain.clone()),
            ("fake-alias", aliased.clone()),
        ];
        let service = serve(&claude_models(&up.url, &entries), 1000);
        let id = first_turn(&service, first).await;
        next_turn(&service, &up, &id, next, stream).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_continuation_survives_the_failure_of_its_account() {
    // The first key answers the first turn only.
    for stream in [false, true] {
        let used = AtomicBool::new(false);
        let up = upstream(move |sent, _| match sent.key.as_str() {
            "fake-once" if used.swap(true, Ordering::SeqCst) => json_reply(500, "boom"),
            _ => answer(&sent.body),
        })
        .await;
        let service = serve(&claude(&up.url, &["fake-once", "fake-ok"]), 1000);
        let id = first_turn(&service, MODEL).await;
        assert_eq!(up.keys(), ["fake-once"]);
        let served = next_turn(&service, &up, &id, MODEL, stream).await;
        assert_eq!(served.key, "fake-ok");
        assert_eq!(up.keys(), ["fake-once", "fake-ok"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_messages_errors_keep_the_claude_shape() {
    let up = upstream(|sent, _| {
        let text = sent.body["messages"].to_string();
        if text.contains("MODE_429") {
            quota_reply()
        } else if text.contains("MODE_BREAK") {
            broken(3)
        } else {
            answer(&sent.body)
        }
    })
    .await;
    let service = serve(&claude(&up.url, &["fake-a", "fake-b"]), 1000);
    let request = |content: &str, stream: bool| {
        json!({"model":MODEL,"max_tokens":5,"stream":stream,"messages":[{"role":"user","content":content}]}).to_string()
    };
    // No key, and a wrong query key ahead of the right one: nothing reaches the upstream.
    let url = format!("http://127.0.0.1:{}/v1/messages", service.port);
    for url in [url.clone(), format!("{url}?key=nope&key={CLIENT_KEY}")] {
        let got = read(wreq::Client::new().post(url).body("{}")).await;
        assert_eq!(got.status, 401, "{}", got.text);
        claude_error(&got, "authentication_error");
    }
    assert!(up.sent().is_empty());

    let got = post(&service, "/v1/messages", &request("MODE_BREAK", true)).await;
    assert_eq!(got.status, 200, "{}", got.text);
    let kinds: Vec<&str> = got.text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
    assert_eq!(kinds.first(), Some(&"message_start"), "{}", got.text);
    assert_eq!(kinds.last(), Some(&"error"), "{}", got.text);
    let data = got
        .text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .next_back()
        .unwrap();
    let error: Value = serde_json::from_str(data).unwrap();
    assert!(error.get("request_id").is_none(), "SSE has no HTTP request_id: {data}");

    let got = post(&service, "/v1/messages", &request("MODE_429", true)).await;
    assert_eq!(got.status, 429, "{}", got.text);
    let wait: u64 = got.header("retry-after").parse().unwrap();
    assert!(wait >= 30, "{wait}");
    let error = claude_error(&got, "rate_limit_error");
    assert_eq!(error["error"]["message"], "slow down", "{}", got.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_an_empty_credit_balance_moves_to_the_next_credential() {
    let empty = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;
    let up = upstream(move |sent, _| match sent.key.as_str() {
        "fake-empty" => json_reply(400, empty),
        _ => answer(&sent.body),
    })
    .await;
    // The key rests as after a 402, not as after a passing error, whose cooldown is off here.
    let config = claude(&up.url, &["fake-empty", "fake-funded"]).replacen(
        "routing:\n",
        "routing:\n  cooldown:\n    transient-error-cooldown-seconds: -1\n",
        1,
    );
    let service = serve(&config, 1000);
    for _ in 0..2 {
        let got = post(&service, "/v1/messages", &chat(false)).await;
        assert_eq!(got.status, 200, "{}", got.text);
    }
    assert_eq!(up.keys(), ["fake-empty", "fake-funded", "fake-funded"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_cloudflare_1010_cools_nothing_and_still_fails_over() {
    let blocked = || (axum::http::StatusCode::FORBIDDEN, "error code: 1010").into_response();
    let up = upstream(move |sent, n| if n == 0 { blocked() } else { answer(&sent.body) }).await;
    let retry = "  retry:\n    request-retry: 1\n    max-retry-interval: 3\napi-keys:";
    let tail = claude(&up.url, &["fake-a"]).replace("api-keys:", retry);
    let service = serve(&tail, 1000);
    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 403, "{}", got.text);
    assert_eq!(up.sent().len(), 1, "the refusal is not retried");
    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 200, "{}", got.text);

    let up = upstream(move |sent, _| match sent.key.as_str() {
        "fake-blocked" => blocked(),
        _ => answer(&sent.body),
    })
    .await;
    let service = serve(&claude(&up.url, &["fake-blocked", "fake-ok"]), 1000);
    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(up.keys(), ["fake-blocked", "fake-ok"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_fable_weekly_rejection_leaves_the_credential_usable() {
    const FABLE: &str = "claude-fable-5";
    let up = upstream(|sent, _| {
        if sent.body["model"] != FABLE {
            return answer(&sent.body);
        }
        let headers = [
            ("anthropic-ratelimit-unified-status", "rejected"),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "seven_day_overage_included",
            ),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-unified-overage-status", "rejected"),
        ];
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        (axum::http::StatusCode::TOO_MANY_REQUESTS, headers, body).into_response()
    })
    .await;
    let models = format!("            - name: {MODEL}\n            - name: {FABLE}\n");
    let service = serve(&claude_models(&up.url, &[("fake-a", models)]), 1000);
    let got = post(&service, "/v1/messages", &chat(false).replace(MODEL, FABLE)).await;
    assert_eq!(got.status, 429, "{}", got.text);
    let got = post(&service, "/v1/messages", &chat(false)).await;
    assert_eq!(got.status, 200, "{}", got.text);
}
