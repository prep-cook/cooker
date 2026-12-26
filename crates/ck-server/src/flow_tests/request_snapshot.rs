//! One configuration version per request.

use super::*;

/// One configuration version per request: a publication that lands while
/// the request body is still arriving changes later requests only. The new version adds a
/// `load-balancers` route `lb`; the request that was admitted before it keeps routing `lb`
/// under its own snapshot (an unknown model, never sent upstream), and the next request uses
/// the published route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_during_the_body_read_leaves_the_request_on_its_snapshot() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let reply = r#"{"id":"c","object":"chat.completion","model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(reply)]).await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: '{}/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let rt = crate::testing::runtime(&entries).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());
    let body = r#"{"model":"lb","messages":[{"role":"user","content":"hi"}]}"#;
    let request = |body: &str| {
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
    };
    async fn status(client: &mut tokio::net::TcpStream) -> String {
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        String::from_utf8_lossy(&response)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    // The head and half the body: the handler took its snapshot and admitted the request.
    let mut early = tokio::net::TcpStream::connect(addr).await.unwrap();
    early.write_all(request(body).as_bytes()).await.unwrap();
    early.write_all(&body.as_bytes()[..10]).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while rt.control.request_ids().live() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "the request was never admitted");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let mut next = Config::parse(&format!(
        "{entries}load-balancers:\n  - name: lb\n    targets: [mock/up-model]\n"
    ))
    .unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
    early.write_all(&body.as_bytes()[10..]).await.unwrap();
    let first = status(&mut early).await;
    assert!(
        !first.contains(" 200 "),
        "the admitted request used the later route: {first}"
    );
    assert_eq!(
        upstream.requests(),
        0,
        "the admitted request reached the later route's target"
    );

    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{body}", request(body)).as_bytes())
        .await
        .unwrap();
    let second = status(&mut later).await;
    assert!(
        second.contains(" 200 "),
        "the published route serves later requests: {second}"
    );
    assert_eq!(upstream.requests(), 1);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// A request selects under the `routing` of the
/// version it was admitted under (old `Lease::policy`). While its body arrives, a
/// publication excludes A, or puts B first; the request is still served by A, and the
/// next request follows the published routing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_changing_the_routing_leaves_the_running_request_on_its_own() {
    use tokio::io::AsyncWriteExt as _;
    for (name, published) in [
        (
            "exclude",
            "  providers:\n    order: [up-a, up-b]\n    exclude: [up-a]\n",
        ),
        ("order", "  providers:\n    order: [up-b, up-a]\n"),
    ] {
        let a = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
        let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
        let entries = two_entries(&a.url(), &b.url());
        let text = format!("{entries}routing:\n  session-affinity: false\n  providers:\n    order: [up-a, up-b]\n");
        let (rt, addr, server) = serving(&text).await;
        let early = admitted(&rt, addr).await;
        publish(
            &rt,
            &format!("{entries}routing:\n  session-affinity: false\n{published}"),
        );
        let status = finish(early).await;
        assert!(status.contains(" 200 "), "{name}: {status}");
        assert_eq!(
            (a.requests(), b.requests()),
            (1, 0),
            "{name}: the admitted request used the later routing"
        );
        let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
        later
            .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
            .await
            .unwrap();
        let status = status_line(&mut later).await;
        assert!(status.contains(" 200 "), "{name}: {status}");
        assert_eq!(
            (a.requests(), b.requests()),
            (1, 1),
            "{name}: the next request follows the published routing"
        );
        server.abort();
        let _ = server.await;
        rt.finish_shutdown().await.unwrap();
    }
}

/// A request resolves its model in the registry of its
/// own configuration. While its body arrives, a publication turns on
/// `force-model-prefix`, which removes the bare name `up-model` (only `edge/up-model`
/// stays); the admitted request still resolves the bare name, the next one does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_changing_the_prefix_mapping_leaves_the_running_request_on_its_registry() {
    use tokio::io::AsyncWriteExt as _;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, prefix: edge, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&entries).await;
    let early = admitted(&rt, addr).await;
    publish(&rt, &format!("{entries}routing:\n  force-model-prefix: true\n"));
    assert!(
        rt.registry().providers("up-model").is_empty(),
        "the published registry hides the bare name"
    );
    let status = finish(early).await;
    assert!(
        status.contains(" 200 "),
        "the admitted request lost its bare model name: {status}"
    );
    assert_eq!(upstream.requests(), 1);
    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    let status = status_line(&mut later).await;
    assert!(
        status.contains(" 400 "),
        "the next request resolves under the published registry: {status}"
    );
    assert_eq!(upstream.requests(), 1);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// A credential added during the upload is live, but does not add a model to the admitted view.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_reload_during_upload_does_not_expand_the_admitted_registry() {
    use tokio::io::AsyncWriteExt as _;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&entries).await;
    let creds: Vec<_> = rt.store.snapshot().iter().map(|c| c.as_ref().clone()).collect();
    rt.store.reconcile(Vec::new());
    let early = admitted(&rt, addr).await;
    rt.store.reconcile(creds);
    assert!(!rt.registry().providers("up-model").is_empty());
    let status = finish(early).await;
    assert!(
        status.contains(" 400 "),
        "upload picked up a later model registration: {status}"
    );
    assert_eq!(upstream.requests(), 0);
    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    let status = status_line(&mut later).await;
    assert!(
        status.contains(" 200 "),
        "new admission lost the live registration: {status}"
    );
    assert_eq!(upstream.requests(), 1);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// Publication affects response-header forwarding for later requests only.
#[tokio::test]
async fn a_publication_changing_header_passthrough_leaves_the_request_on_its_snapshot() {
    use tokio::io::AsyncWriteExt as _;
    let reply = stream_upstream::Reply::json(REPLY).header("x-upstream-probe", "seen");
    let upstream = stream_upstream::StreamUpstream::start([reply.clone(), reply]).await;
    let entries = two_entries(&upstream.url(), &upstream.url());
    let (rt, addr, server) = serving(&entries).await;
    let mut early = admitted(&rt, addr).await;
    publish(&rt, &format!("{entries}requests:\n  passthrough-headers: true\n"));
    early.write_all(&BODY.as_bytes()[10..]).await.unwrap();
    let early = response_text(&mut early).await;
    assert!(early.starts_with("HTTP/1.1 200 "));
    assert!(!early.contains("x-upstream-probe: seen"));
    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    let later = response_text(&mut later).await;
    assert!(later.starts_with("HTTP/1.1 200 "));
    assert!(later.contains("x-upstream-probe: seen"));
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_uses_the_routing_snapshot_taken_before_reading_the_body() {
    use tokio::io::AsyncWriteExt as _;
    const MODEL: &str = "claude-sonnet-4-5-20250929";
    const BODY: &str =
        r#"{"model":"claude-sonnet-4-5-20250929","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#;
    const ANSWER: &str = r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"old routing"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#;
    let a = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(ANSWER)]).await;
    let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(ANSWER)]).await;
    let entries = format!(
        "api-keys:\n  claude:\n    - {{name: first, base-url: '{}', keys: [{{api-key: key-a, models: [{{name: {MODEL}}}]}}]}}\n    - {{name: second, base-url: '{}', keys: [{{api-key: key-b, models: [{{name: {MODEL}}}]}}]}}\n",
        a.url(),
        b.url()
    );
    let (rt, addr, server) = serving(&format!(
        "{entries}routing:\n  providers:\n    order: [first, second]\n"
    ))
    .await;
    let mut early = admitted_to(&rt, addr, "/v1/messages", BODY).await;
    publish(&rt, &format!("{entries}routing:\n  providers:\n    exclude: [first]\n"));
    early.write_all(&BODY.as_bytes()[10..]).await.unwrap();
    let status = status_line(&mut early).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!((a.requests(), b.requests()), (1, 0));

    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = head(BODY).replacen("/v1/chat/completions", "/v1/messages", 1);
    later.write_all(format!("{head}{BODY}").as_bytes()).await.unwrap();
    let status = status_line(&mut later).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!((a.requests(), b.requests()), (1, 1));
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}
