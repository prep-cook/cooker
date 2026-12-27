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

#[test]
fn failures_only_expire_through_the_hourly_purge() {
    let cfg =
        Config::parse("management:\n  secret-key: '$2a$04$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n")
            .unwrap();
    let access = Access::new(&cfg, super::super::Options::default());
    let fail = |ip: &str| assert!(access.place(counted(ip)).is_ok(), "{ip} is banned");
    for _ in 0..4 {
        fail("203.0.113.9");
    }
    fail("203.0.113.10");
    for _ in 0..5 {
        fail("198.51.100.1");
    }
    let count = |ip: &str| access.attempts().by_address.get(&counted(ip)).map(|a| a.failed);
    // A purge within two hours of the last failure keeps every record.
    access.purge_stale(Instant::now() + MAX_IDLE - Duration::from_secs(60));
    assert_eq!(count("203.0.113.9"), Some(4));
    // Past the idle limit, idle records go; a ban still running stays.
    let banned = counted("198.51.100.1");
    access.attempts().by_address.get_mut(&banned).unwrap().blocked_until =
        Some(Instant::now() + MAX_IDLE + Duration::from_secs(600));
    access.purge_stale(Instant::now() + MAX_IDLE + Duration::from_secs(1));
    assert_eq!(count("203.0.113.9"), None);
    assert_eq!(count("203.0.113.10"), None);
    assert!(access.attempts().by_address.contains_key(&banned), "banned until +30m");
    // The forgiven client starts a fresh count: no ban on its next failure.
    fail("203.0.113.9");
    assert_eq!(count("203.0.113.9"), Some(1));
    let entry = counted("203.0.113.9");
    assert!(access.attempts().by_address[&entry].blocked_until.is_none());
}

#[test]
fn the_addresses_kept_are_bounded_and_a_banned_one_goes_last() {
    let (access, _) = keyed("");
    let fail = |ip: &str| assert!(access.place(counted(ip)).is_ok_and(|place| place.is_some()), "{ip}");
    let kept = |ip: &str| access.attempts().by_address.contains_key(&counted(ip));
    let long_ago = Instant::now();
    std::thread::sleep(Duration::from_millis(2));
    for host in 0..MAX_ADDRESSES {
        fail(&format!("10.0.{}.{}", host / 256, host % 256));
    }
    for _ in 0..4 {
        fail("10.0.0.0");
    }
    for (address, entry) in &mut access.attempts().by_address {
        if [counted("10.0.0.0"), counted("10.0.0.1")].contains(address) {
            entry.last_activity = long_ago;
        }
    }
    fail("10.0.0.2");
    assert!(kept("10.0.0.1"), "an address that is kept needs no room");

    fail("192.0.2.1");
    assert!(!kept("10.0.0.1"), "the oldest that is not banned");
    assert!(kept("10.0.0.0") && kept("192.0.2.1"));
    assert_eq!(access.attempts().by_address.len(), MAX_ADDRESSES);

    for entry in access.attempts().by_address.values_mut() {
        entry.blocked_until = Some(Instant::now() + BAN);
    }
    fail("192.0.2.2");
    assert!(!kept("10.0.0.0"), "the oldest of all when all are banned");
    assert_eq!(access.attempts().by_address.len(), MAX_ADDRESSES);

    // An address whose key is being checked makes no room, or its next attempt would not count.
    let state = |ip: &str| {
        let attempts = access.attempts();
        let entry = &attempts.by_address[&counted(ip)];
        (entry.failed, entry.checking)
    };
    let first = access.place(counted("192.0.2.2"));
    fail("192.0.2.3");
    assert_eq!(state("192.0.2.2"), (1, 1));
    let second = access.place(counted("192.0.2.2"));
    drop(first);
    assert_eq!(state("192.0.2.2"), (2, 1));
    drop(second);
    assert_eq!(state("192.0.2.2"), (3, 0));
}

#[test]
fn an_ipv6_address_counts_with_its_64_and_an_ipv4_address_alone() {
    for (ip, same) in [
        ("2001:db8:1:2::1", "2001:db8:1:2:ffff:ffff:ffff:ffff"),
        ("::ffff:203.0.113.9", "203.0.113.9"),
        ("64:ff9b::203.0.113.9", "203.0.113.9"),
    ] {
        assert!(counted(ip).is_some());
        assert_eq!(counted(ip), counted(same), "{ip}");
    }
    for (ip, other) in [
        ("2001:db8:1:2::1", "2001:db8:1:3::1"),
        ("203.0.113.9", "203.0.113.10"),
        ("::ffff:203.0.113.9", "::ffff:203.0.113.10"),
        ("127.0.0.1", "::1"),
        ("", "::1"),
    ] {
        assert_ne!(counted(ip), counted(other), "{ip}");
    }
}

/// An access whose stored key is `fake-secret` and whose `CK_MANAGEMENT_PASSWORD` is `password`.
fn keyed(password: &str) -> (Access, Config) {
    let hash = bcrypt::hash("fake-secret", 4).unwrap();
    let cfg = Config::parse(&format!("management:\n  secret-key: '{hash}'\n")).unwrap();
    let options = super::super::Options {
        management_password: Some(password.into()),
        ..Default::default()
    };
    (Access::new(&cfg, options), cfg)
}

#[tokio::test]
async fn another_address_of_the_same_64_is_no_way_around_the_ban() {
    let work = tokio_util::task::TaskTracker::new();
    let (access, cfg) = keyed("fake-env");
    for host in 1..=5 {
        let ip = format!("2001:db8:1:2::{host}");
        let wrong = access.authenticate(&cfg, &ip, false, b"wrong", &work).await;
        assert_eq!(wrong.unwrap_err().0, StatusCode::UNAUTHORIZED, "{ip}");
    }
    let sixth = access.authenticate(&cfg, "2001:db8:1:2::6", false, b"fake-env", &work);
    assert_eq!(sixth.await.unwrap_err().0, StatusCode::FORBIDDEN);
    let neighbour = access.authenticate(&cfg, "2001:db8:1:3::1", false, b"fake-env", &work);
    neighbour.await.unwrap();
}

/// The password is compared only for a guess that has its place: here five wrong ones, sent
/// just before, hold them all.
#[tokio::test]
async fn a_guess_of_the_environment_password_waits_for_its_place() {
    let work = tokio_util::task::TaskTracker::new();
    let (access, cfg) = keyed("fake-env");
    let guesses: [&[u8]; 6] = [b"wrong", b"wrong", b"wrong", b"wrong", b"wrong", b"fake-env"];
    let sent = guesses.map(|key| access.authenticate(&cfg, "127.0.0.1", true, key, &work));
    let answers = futures_util::future::join_all(sent).await;
    let statuses: Vec<StatusCode> = answers.into_iter().map(|answer| answer.unwrap_err().0).collect();
    assert_eq!(statuses[..5], [StatusCode::UNAUTHORIZED; 5]);
    assert_eq!(statuses[5], StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_request_without_a_key_is_refused_and_not_counted() {
    let work = tokio_util::task::TaskTracker::new();
    let (access, cfg) = keyed("fake-env");
    let attempt = |key: &'static [u8]| access.authenticate(&cfg, "127.0.0.1", true, key, &work);
    for _ in 0..4 {
        assert_eq!(attempt(b"wrong").await.unwrap_err().1, "invalid management key");
    }
    for _ in 0..6 {
        let missing = attempt(b"").await.unwrap_err();
        assert_eq!(missing, (StatusCode::UNAUTHORIZED, "missing management key".into()));
    }
    // The right password clears the failures, as the stored key does.
    attempt(b"fake-env").await.unwrap();
    assert_eq!(attempt(b"wrong").await.unwrap_err().0, StatusCode::UNAUTHORIZED);
    attempt(b"fake-secret").await.unwrap();
}

/// Wrong keys that arrive together get no more hashes than the ban allows, and a caller who
/// leaves before the answer has used its attempt.
#[tokio::test]
async fn attempts_in_flight_count_toward_the_ban() {
    use futures_util::FutureExt as _;
    let work = tokio_util::task::TaskTracker::new();
    let (access, cfg) = keyed("");
    let attempt = |ip, key: &'static [u8]| access.authenticate(&cfg, ip, true, key, &work);

    let together = futures_util::future::join_all((0..20).map(|_| attempt("127.0.0.1", b"wrong"))).await;
    let answered = |status: StatusCode| together.iter().filter(|r| r.as_ref().unwrap_err().0 == status).count();
    assert_eq!(answered(StatusCode::UNAUTHORIZED), 5);
    assert_eq!(answered(StatusCode::FORBIDDEN), 15);

    for _ in 0..5 {
        // One poll starts the hash; then the caller is gone.
        let _ = attempt("::1", b"wrong").now_or_never();
    }
    let banned = attempt("::1", b"fake-secret").await.unwrap_err();
    assert_eq!(banned.0, StatusCode::FORBIDDEN);
}

/// A right key clears the failures before it, and any number of requests may bring it at once.
#[tokio::test]
async fn a_right_key_is_never_banned_for_its_own_attempts() {
    let work = tokio_util::task::TaskTracker::new();
    let (access, cfg) = keyed("");
    let attempt = |key: &'static [u8]| access.authenticate(&cfg, "127.0.0.1", true, key, &work);
    for _ in 0..2 {
        for _ in 0..4 {
            assert_eq!(attempt(b"wrong").await.unwrap_err().0, StatusCode::UNAUTHORIZED);
        }
        for answer in futures_util::future::join_all((0..20).map(|_| attempt(b"fake-secret"))).await {
            answer.unwrap();
        }
    }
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
