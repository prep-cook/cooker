use super::*;

/// The hourly purge belongs to the management state: shutdown stops it and joins
/// it, rather than leaving it asleep for up to an hour.
#[tokio::test]
async fn shutdown_stops_and_joins_the_hourly_purge() {
    let root = std::env::temp_dir().join(format!("access-purge-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let config = std::sync::Arc::new(crate::testing::config_store(&root.join("config.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(config.clone()).unwrap();
    let mut cfg = config.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(
        cfg,
        Vec::new(),
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
        db.clone(),
    );
    let state = Management::new(rt, config);
    // The purge task holds the only extra weak reference that ends with it.
    let running = std::sync::Arc::weak_count(&state);
    tokio::time::timeout(Duration::from_secs(5), state.shutdown())
        .await
        .expect("shutdown joins its work");
    assert!(
        std::sync::Arc::weak_count(&state) < running,
        "the purge task ended with shutdown"
    );
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

/// gin's NoRoute ran the management middleware, so an unknown `/v0/management` path or
/// method answers like a known one until the caller authenticates.
#[tokio::test]
async fn unknown_management_routes_answer_behind_the_guard() {
    use tower::ServiceExt as _;
    let root = std::env::temp_dir().join(format!("access-no-route-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let config = std::sync::Arc::new(crate::testing::config_store(&root.join("config.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(config.clone()).unwrap();
    let mut cfg = config.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(
        cfg,
        Vec::new(),
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
        db.clone(),
    );
    let call = |state: &std::sync::Arc<Management>, method: &str, uri: &str, key: Option<&str>| {
        let mut request = axum::http::Request::builder().method(method).uri(uri);
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let app = super::super::router(state.clone());
        async move {
            let response = app
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    // An unknown path, and a known path with a method it does not serve.
    let unknown = [
        ("GET", "/v0/management/no-such-route"),
        ("GET", "/v0/management/reset-quota"),
    ];

    let options = |password: &str| super::super::Options {
        management_password: Some(password.into()),
        ..Default::default()
    };
    let keyless = Management::with_options(rt.clone(), config.clone(), options(""));
    for (method, uri) in unknown {
        let (status, body) = call(&keyless, method, uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert!(body.contains(KEY_NOT_SET), "{method} {uri}: {body}");
    }
    assert_eq!(
        call(&keyless, "GET", "/v0/elsewhere", None).await.0,
        StatusCode::NOT_FOUND
    );
    keyless.shutdown().await;

    let keyed = Management::with_options(rt, config, options("no-route-key"));
    for (method, uri) in unknown {
        let (status, body) = call(&keyed, method, uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        let (status, body) = call(&keyed, method, uri, Some("no-route-key")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
    }
    keyed.shutdown().await;
    drop((keyed, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn failures_only_expire_through_the_hourly_purge() {
    let cfg =
        Config::parse("management:\n  secret-key: '$2a$04$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n")
            .unwrap();
    let access = Access::new(&cfg, super::super::Options::default());
    for _ in 0..4 {
        access.fail("203.0.113.9");
    }
    access.fail("203.0.113.10");
    for _ in 0..5 {
        access.fail("198.51.100.1");
    }
    let count = |ip: &str| access.attempts().by_ip.get(ip).map(|a| a.count);
    // A purge within two hours of the last failure keeps every record.
    access.purge_stale(Instant::now() + MAX_IDLE - Duration::from_secs(60));
    assert_eq!(count("203.0.113.9"), Some(4));
    // Past the idle limit, idle records go; a ban still running stays.
    access.attempts().by_ip.get_mut("198.51.100.1").unwrap().blocked_until =
        Some(Instant::now() + MAX_IDLE + Duration::from_secs(600));
    access.purge_stale(Instant::now() + MAX_IDLE + Duration::from_secs(1));
    assert_eq!(count("203.0.113.9"), None);
    assert_eq!(count("203.0.113.10"), None);
    assert!(
        access.attempts().by_ip.contains_key("198.51.100.1"),
        "banned until +30m"
    );
    // The forgiven client starts a fresh count: no ban on its next failure.
    access.fail("203.0.113.9");
    assert_eq!(count("203.0.113.9"), Some(1));
    assert!(access.attempts().by_ip["203.0.113.9"].blocked_until.is_none());
}

/// Without a configured secret, Go refuses even the local password. The standalone
/// TUI's password is accepted from loopback only, and keeps routes on after reloads.
#[tokio::test]
async fn standalone_local_password_works_without_a_secret() {
    let work = tokio_util::task::TaskTracker::new();
    let cfg = Config::parse("management:\n  allow-remote: true\n").unwrap();
    let options = |standalone| super::super::Options {
        local_password: "fake-local".into(),
        management_password: Some(String::new()),
        standalone,
        ..Default::default()
    };
    let plain = Access::new(&cfg, options(false));
    let refused = plain.authenticate(&cfg, "127.0.0.1", true, b"fake-local", &work).await;
    assert_eq!(refused.unwrap_err().1, "remote management key not set");
    plain.config_published(&cfg);
    assert!(!plain.available());

    let access = Access::new(&cfg, options(true));
    assert!(
        access
            .authenticate(&cfg, "127.0.0.1", true, b"fake-local", &work)
            .await
            .is_ok()
    );
    let wrong = access.authenticate(&cfg, "127.0.0.1", true, b"wrong", &work).await;
    assert_eq!(wrong.unwrap_err().1, "invalid management key");
    let remote = access
        .authenticate(&cfg, "203.0.113.9", false, b"fake-local", &work)
        .await;
    assert_eq!(remote.unwrap_err().1, "remote management key not set");
    access.config_published(&cfg);
    assert!(access.available());
}

#[test]
fn go_duration_rounds_half_up_to_seconds() {
    let cases = [
        (Duration::from_millis(1_799_400), "29m59s"),
        (Duration::from_millis(1_799_500), "30m0s"),
        (Duration::from_secs(1800), "30m0s"),
        (Duration::from_millis(400), "0s"),
        (Duration::from_secs(59), "59s"),
        (Duration::from_secs(3600), "1h0m0s"),
        (Duration::from_secs(3661), "1h1m1s"),
    ];
    for (d, want) in cases {
        assert_eq!(go_duration_seconds(d), want, "{d:?}");
    }
}

#[test]
fn authenticated_answers_are_no_store_unless_the_handler_said_so() {
    for (handler, want) in [
        (None, "no-store"),
        (Some("no-cache"), "no-store"),
        (Some("max-age=60"), "no-store"),
        (Some("private, No-Store, max-age=0"), "private, No-Store, max-age=0"),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(value) = handler {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
        }
        no_store(&mut headers);
        assert_eq!(headers[header::CACHE_CONTROL], want, "{handler:?}");
    }
}

#[test]
fn only_a_bearer_authorization_carries_the_key() {
    let get = |pairs: &[(&'static str, &str)]| {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, v.parse().unwrap());
        }
        String::from_utf8(provided_key(&h).to_vec()).unwrap()
    };
    assert_eq!(get(&[("authorization", "Bearer  k")]), " k");
    assert_eq!(get(&[("authorization", "bEaReR k")]), "k");
    assert_eq!(
        get(&[("authorization", "Bearer a"), ("authorization", "Bearer b")]),
        "a"
    );
    assert_eq!(get(&[("authorization", "Basic k")]), "");
    assert_eq!(get(&[("authorization", "raw")]), "");
    assert_eq!(get(&[("x-management-key", "m")]), "");
    assert_eq!(get(&[("authorization", "Bearer "), ("x-management-key", "m")]), "");
}
