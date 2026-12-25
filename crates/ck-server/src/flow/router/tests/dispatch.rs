use super::*;

#[tokio::test]
async fn model_router_local_refusal_does_not_refresh_implicit_affinity() {
    assert_implicit_affinity_refresh(false).await;
}

#[tokio::test]
async fn model_router_refreshes_implicit_affinity_when_the_attempt_sends() {
    assert_implicit_affinity_refresh(true).await;
}

async fn assert_implicit_affinity_refresh(sends: bool) {
    let upstream = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::json(REPLY),
        stream_upstream::Reply::status(400, "application/json", BOOM),
    ])
    .await;
    let text = format!(
        "access:\n  api-keys: [synthetic-client]\napi-keys:\n  openai-compatibility:\n    - {{name: probe, base-url: '{}/v1', keys: [{{api-key: synthetic-upstream}}], models: [{{name: glm-5.3, alias: top}}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\nrouting:\n  session-affinity: true\n  session-affinity-ttl: 1m\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let headers = "authorization: Bearer synthetic-client\r\n";
    let mut first = send_chat(addr, CHAT, headers).await;
    assert!(response_text(&mut first).await.starts_with("HTTP/1.1 200 "));
    assert_eq!(
        upstream.captured().iter().map(wire_model).collect::<Vec<_>>(),
        ["glm-5.3"]
    );
    let lcp = session::lcp::lcp_request("openai", CHAT.as_bytes(), "synthetic-client").unwrap();
    let namespace = lcp.namespace("top");
    let selector = rt.control.selector();
    let before = Instant::now();
    assert!(
        selector.lcp_find(&namespace, lcp.prepared(), before).is_some(),
        "prime did not bind LCP"
    );
    let body = if sends { CHAT } else { STRICT_CHAT };
    let mut refused = send_chat(addr, body, headers).await;
    assert!(response_text(&mut refused).await.starts_with("HTTP/1.1 400 "));
    assert_eq!(upstream.captured().len(), 1 + usize::from(sends));
    assert_eq!(
        selector
            .lcp_find(&namespace, lcp.prepared(), before + Duration::from_secs(60))
            .is_some(),
        sends,
        "only a dispatch should extend the existing LCP lifetime"
    );
    finish(rt, server).await;
}

#[tokio::test]
async fn model_router_local_refusal_releases_selection_probe() {
    use ck_quota::upstream::{Action, CoolingRules, Failed, Observed};

    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: probe, base-url: '{}/v1', keys: [{{api-key: synthetic-upstream}}], models: [{{name: glm-5.3, alias: top}}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let id = &rt.store.snapshot()[0].id;
    let cooldowns = rt.control.selector().upstream();
    let rules = CoolingRules::default();
    let now = Instant::now();
    let cooled_at = now - rules.max_trusted_cooldown - Duration::from_secs(1);
    cooldowns.apply(
        id,
        "top",
        &Observed::Failure(Failed {
            status: 429,
            go_status: 429,
            retry_after: Some(Duration::from_secs(24 * 3600)),
            text: "usage_limit_reached".into(),
            action: Action {
                cooldown: true,
                ..Action::default()
            },
            ..Failed::default()
        }),
        &rules,
        cooldowns.outside_selection_generation(),
        cooldowns.dispatch(),
        cooled_at,
    );
    assert!(cooldowns.wait(id, "top", cooled_at).is_some());
    assert!(cooldowns.wait(id, "top", now).is_none());
    let mut refused = send_chat(addr, STRICT_CHAT, "").await;
    assert!(response_text(&mut refused).await.starts_with("HTTP/1.1 400 "));
    assert!(upstream.captured().is_empty());
    assert!(
        cooldowns.wait(id, "top", Instant::now()).is_none(),
        "a local refusal stranded the probe"
    );
    let mut valid = send_chat(addr, CHAT, "").await;
    assert!(response_text(&mut valid).await.starts_with("HTTP/1.1 200 "));
    assert_eq!(upstream.captured().len(), 1);
    finish(rt, server).await;
}

#[tokio::test]
async fn model_router_records_activity_for_actual_sent_failure() {
    let upstream =
        stream_upstream::StreamUpstream::start([stream_upstream::Reply::status(500, "application/json", BOOM)]).await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: probe, base-url: '{}/v1', keys: [{{api-key: synthetic-upstream}}], models: [{{name: wire, alias: top}}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\nrouting:\n  retry: {{request-retry: 0, max-retry-credentials: 1}}\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let mut failed = send_chat(addr, CHAT, "").await;
    assert!(response_text(&mut failed).await.starts_with("HTTP/1.1 500 "));
    assert_eq!(upstream.captured().len(), 1);
    let id = &rt.store.snapshot()[0].id;
    let activity = rt.store.activity(id);
    assert_eq!((activity.success, activity.failed), (0, 1));
    assert_eq!(activity.recent.iter().map(|&(_, _, failed)| failed).sum::<u64>(), 1);
    assert_eq!(rt.store.stats().failure, 1);
    finish(rt, server).await;
}

#[tokio::test]
async fn model_router_ordinary_direct_requests_bind_a_fresh_explicit_session_atomically() {
    assert_concurrent_explicit_session("top", true).await;
}

#[tokio::test]
async fn model_router_routed_requests_still_defer_affinity_at_the_dispatch_gate() {
    assert_concurrent_explicit_session("smart", false).await;
}

async fn assert_concurrent_explicit_session(model: &str, sticky: bool) {
    let first = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::json(REPLY),
        stream_upstream::Reply::json(REPLY),
    ])
    .await;
    let second = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::json(REPLY),
        stream_upstream::Reply::json(REPLY),
    ])
    .await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: first, base-url: '{}/v1', keys: [{{api-key: synthetic-first}}], models: [{{name: wire-a, alias: top}}]}}\n    - {{name: second, base-url: '{}/v1', keys: [{{api-key: synthetic-second}}], models: [{{name: wire-b, alias: top}}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\nrouting:\n  strategy: round-robin\n  session-affinity: true\n",
        first.url(),
        second.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let (ready, selected) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    let body = CHAT.replace("smart", model);
    let headers = "x-session-id: new-explicit-session\r\n";
    let mut held = send_chat(addr, &body, headers).await;
    tokio::time::timeout(Duration::from_secs(10), selected)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.captured().len() + second.captured().len(), 0);
    let mut concurrent = send_chat(addr, &body, headers).await;
    assert!(response_text(&mut concurrent).await.starts_with("HTTP/1.1 200 "));
    assert_eq!(first.captured().len() + second.captured().len(), 1);
    resume.send(()).unwrap();
    assert!(response_text(&mut held).await.starts_with("HTTP/1.1 200 "));
    let sends = [first.captured().len(), second.captured().len()];
    assert_eq!(sends.iter().sum::<usize>(), 2);
    assert_eq!(sends[0] != sends[1], sticky, "send counts: {sends:?}");
    finish(rt, server).await;
}
