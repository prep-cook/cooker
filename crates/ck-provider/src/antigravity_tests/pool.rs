use super::*;

/// Go TestAntigravityPoolConfigIdleTimeoutCustomAndCap.
#[test]
fn pool_settings_follow_go() {
    let pooled = |secs: u64, max: usize| PoolSettings::Pooled {
        idle_timeout: Duration::from_secs(secs),
        max_idle_per_host: max,
    };
    let cases = [
        ("", PoolSettings::Short),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: false}}",
            PoolSettings::Short,
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true}}",
            pooled(30, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, idle-conn-timeout: 15s}}",
            pooled(15, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, idle-conn-timeout: 45s}}",
            pooled(45, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, idle-conn-timeout: 10m}}",
            pooled(210, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, idle-conn-timeout: 500s}}",
            pooled(210, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, idle-conn-timeout: 0s}}",
            PoolSettings::Short,
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, idle-conn-timeout: invalid-timeout}}",
            pooled(30, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, max-idle-conns-per-host: -5}}",
            PoolSettings::Short,
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, max-idle-conns-per-host: 1000000}}",
            pooled(30, 100),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, max-idle-conns-per-host: 0}}",
            pooled(30, 2),
        ),
        (
            "oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true, max-idle-conns-per-host: 7}}",
            pooled(30, 7),
        ),
        (
            "oauth: {providers: {antigravity: {connection-pool: {enabled: true, idle-conn-timeout: 1m30s}}}}",
            pooled(90, 2),
        ),
    ];
    for (yaml, want) in cases {
        assert_eq!(Config::parse(yaml).unwrap().antigravity_pool(), want, "{yaml}");
    }
}

/// A keep-alive HTTP/1.1 server answering `replies` in order (200 `{}` once they run
/// out), counting the connections it accepted and recording each request head.
async fn keep_alive_upstream(
    replies: Vec<(u16, &'static str)>,
) -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let replies = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(replies)));
    let (count, log) = (connections.clone(), heads.clone());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (log, replies) = (log.clone(), replies.clone());
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut reader = BufReader::new(read);
                loop {
                    let (mut head, mut length) = (String::new(), 0usize);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap_or(0);
                        }
                        head.push_str(&line);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).await.unwrap();
                    log.lock().unwrap().push(head);
                    let (status, body) = replies.lock().unwrap().pop_front().unwrap_or((
                        200,
                        r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#,
                    ));
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if write.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (base, connections, heads)
}

fn pooled_scenario(base: &str, id: &str) -> Value {
    let mut s = scenario("gemini_execute_basic").clone();
    s["auth_id"] = Value::String(id.into());
    s["attributes"] = serde_json::json!({ "base_url": base });
    s
}

/// Go TestAntigravityShortModeNeverAdvertisesConnectionCloseAndDisconnects: by default
/// every request opens its own connection, and none says `Connection: close`.
#[tokio::test]
async fn short_mode_never_reuses_or_announces_close() {
    let (base, connections, heads) = keep_alive_upstream(Vec::new()).await;
    let executor = AntigravityExecutor::default();
    let cfg = Config::parse("").unwrap();
    let s = pooled_scenario(&base, "ag-short");
    for _ in 0..3 {
        executor
            .execute_reported(&credential(&s, ""), request(&s), &cfg)
            .await
            .unwrap();
    }
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 3);
    for head in heads.lock().unwrap().iter() {
        assert!(!head.to_ascii_lowercase().contains("\r\nconnection:"), "{head}");
    }
}

/// Go TestNewAntigravityHTTPClientScopesPoolsByAuthIdentity,
/// TestAntigravityConcurrentRequestsReusePooledConnections and
/// TestCloseAntigravityAuthIdleTransportsEvictsIdlePool: with pooling on, a credential
/// reuses its connection, another credential never shares it, and a quota 429 drops the
/// credential's idle connections.
#[tokio::test]
async fn pooled_mode_scopes_connections_by_credential() {
    const RATE_LIMITED: &str = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"RATE_LIMIT_EXCEEDED"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"30s"}]}}"#;
    let ok =
        r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#;
    let (base, connections, _) = keep_alive_upstream(vec![(200, ok), (200, ok), (200, ok), (429, RATE_LIMITED)]).await;
    let executor = AntigravityExecutor::default();
    let cfg = Config::parse("oauth:\n  providers:\n    antigravity: {connection-pool: {enabled: true}}").unwrap();
    let count = || connections.load(std::sync::atomic::Ordering::SeqCst);
    let a = pooled_scenario(&base, "ag-pool-a");
    let b = pooled_scenario(&base, "ag-pool-b");
    executor
        .execute_reported(&credential(&a, ""), request(&a), &cfg)
        .await
        .unwrap();
    executor
        .execute_reported(&credential(&a, ""), request(&a), &cfg)
        .await
        .unwrap();
    assert_eq!(count(), 1, "credential A reuses its connection");
    executor
        .execute_reported(&credential(&b, ""), request(&b), &cfg)
        .await
        .unwrap();
    assert_eq!(count(), 2, "credential B has its own pool");
    let Err(error) = executor.execute_reported(&credential(&a, ""), request(&a), &cfg).await else {
        panic!("expected the scripted 429");
    };
    assert_eq!(error.status, 429);
    assert_eq!(count(), 2, "the 429 came over A's pooled connection");
    // The short cooldown is per model; another model on A needs a new connection.
    let mut other = request(&a);
    other.model = "gemini-3.1-flash-lite".into();
    executor
        .execute_reported(&credential(&a, ""), other, &cfg)
        .await
        .unwrap();
    assert_eq!(count(), 3, "the 429 evicted A's idle connections");
}
