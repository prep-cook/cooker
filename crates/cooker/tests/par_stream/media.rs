//! Old-generation media and pre-commitment behaviours, asserted through the shipped listener.

use std::time::{Duration, Instant};

use crate::mock::{Mock, Reply, sse};
use crate::service::Service;
use crate::{CLIENT_KEY, UPSTREAM_KEY, WAIT, http, mock};
use serde_json::json;

fn start(tail: &str) -> Service {
    let mut service = Service::configured(true, tail);
    service.limit(CLIENT_KEY, 100);
    service.start();
    service
}

/// Two OpenAI-compatible targets for one public name, `up-a` first.
fn two_targets(extra: &str, a: &Mock, b: &Mock, model: &str) -> Service {
    let entry = |name: &str, mock: &Mock| {
        format!(
            "    - name: {name}\n      base-url: {}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{model}]\n",
            mock.base_url()
        )
    };
    start(&format!(
        "routing: {{providers: {{order: [up-a, up-b]}}}}\n{extra}api-keys:\n  openai-compatibility:\n{}{}",
        entry("up-a", a),
        entry("up-b", b)
    ))
}

#[test]
fn a_silent_upstream_fails_over_before_the_first_content() {
    for (case, silent) in [
        ("no headers", Reply::HeldJson(200, "{}".into())),
        (
            "idle body",
            Reply::Sse {
                events: vec![mock::chunk("late", true)],
                hold_before: Some(0),
                truncate: false,
            },
        ),
    ] {
        let (a, b) = (Mock::start(vec![silent]), Mock::start(vec![sse(Some(7))]));
        let service = two_targets(
            "requests: {upstream-timeouts: {header-seconds: 1, idle-seconds: 1}}\n",
            &a,
            &b,
            "{name: up-model, alias: fast}",
        );
        let reply = service.post(CLIENT_KEY, &http::chat(true));
        a.release();
        assert_eq!(reply.status, 200, "{case}: {}", reply.body);
        http::assert_done(&reply);
        assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "{case}");
        service.wait_remaining(93);
    }
}

/// The total deadline ends an answer that never falls idle: the client gets the error event,
/// and no target is asked again.
#[test]
fn the_total_deadline_ends_an_active_stream() {
    // Ten seconds of events that end in a finished answer: only the total deadline can fail it.
    let mut events = vec![mock::chunk("more", false); 40];
    events.extend([mock::chunk("end", true), "[DONE]".into()]);
    let a = Mock::start(vec![Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    }]);
    a.shared.pace.set(Duration::from_millis(250)).unwrap();
    let b = Mock::start(vec![sse(Some(7))]);
    let service = two_targets(
        "requests: {upstream-timeouts: {idle-seconds: 2, total-seconds: 3}}\n",
        &a,
        &b,
        "{name: up-model, alias: fast}",
    );
    let began = Instant::now();
    let reply = service.post(CLIENT_KEY, &http::chat(true));
    assert!(began.elapsed() >= Duration::from_secs(3), "{}", reply.body);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.contains(r#""content":"more""#), "{}", reply.body);
    assert!(!reply.body.contains("[DONE]"), "{}", reply.body);
    let last = reply.body.lines().rfind(|line| line.starts_with("data: ")).unwrap();
    let error: serde_json::Value = serde_json::from_str(&last["data: ".len()..]).unwrap();
    assert_eq!(error["error"]["type"], "server_error", "{}", reply.body);
    assert_eq!(error["error"].get("param"), Some(&serde_json::Value::Null));
    assert!(error["error"].get("status").is_none());
    assert_eq!((a.seen().len(), b.seen().len()), (1, 0));
}

#[test]
fn an_image_answer_without_an_image_fails_over() {
    let empty = r#"{"created":1,"data":[{"b64_json":"","url":"","revised_prompt":"none"}]}"#;
    let full = r#"{"created":1,"data":[{"b64_json":"QUJD"}]}"#;
    let a = Mock::start(vec![Reply::Json(200, empty.into())]);
    let b = Mock::start(vec![Reply::Json(200, full.into())]);
    let service = two_targets("", &a, &b, "{name: image-upstream, alias: image-public, image: true}");
    let reply = http::post_to(
        service.port,
        "/v1/images/generations",
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"image-public","prompt":"a cat"}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["data"][0]["b64_json"], "QUJD", "{}", reply.body);
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1));
}

#[test]
fn a_video_job_and_its_content_use_the_creating_credentials_proxy() {
    // An HTTP proxy receives the absolute URL, so every send through it is recorded here.
    let done = json!({"status":"done","model":"grok-imagine-video","video":{"url":"http://files.invalid/fixture.mp4","duration":8},
        "usage":{"total_tokens":7}});
    let proxy = Mock::start(vec![
        Reply::Json(200, r#"{"request_id":"vid_1"}"#.into()),
        Reply::Json(200, done.to_string()),
        Reply::Audio {
            chunks: vec![b"video-bytes"],
            hold_before: None,
            truncate: false,
        },
    ]);
    let service = start(&format!(
        "api-keys:\n  xai:\n    - name: first\n      base-url: http://xai.invalid/v1\n      keys: [{{api-key: {UPSTREAM_KEY}, proxy-url: 'http://127.0.0.1:{}'}}]\n      models: [{{name: grok-imagine-video}}]\n",
        proxy.port
    ));
    let create = http::post_to(
        service.port,
        "/openai/v1/videos",
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"sora-2","prompt":"waves"}"#,
    );
    assert_eq!(create.status, 200, "{}", create.body);
    let get = |path: &str| {
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        std::io::Write::write_all(
            &mut socket,
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {CLIENT_KEY}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
        let (head, body) = http::read_message(&mut socket).unwrap();
        http::parse(head, body)
    };
    let file = get("/openai/v1/videos/vid_1/content");
    assert_eq!(file.status, 200, "{}", file.body);
    assert_eq!(file.body, "video-bytes");
    let paths: Vec<_> = proxy.seen().into_iter().map(|seen| seen.path).collect();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert_eq!(paths[2], "http://files.invalid/fixture.mp4");
    assert!(paths[1].starts_with("http://xai.invalid/v1/videos/vid_1"), "{paths:?}");
    service.wait_remaining(93);
}
