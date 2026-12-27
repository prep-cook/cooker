use super::*;

const TURN_A: &str = r#"[{"type":"thinking","thinking":"a","signature":"sig-a"},{"type":"tool_use","id":"toolu_a","name":"read","input":{"path":"a"}}]"#;
const TURN_B: &str = r#"[{"type":"thinking","thinking":"b","signature":"sig-b"},{"type":"tool_use","id":"toolu_b","name":"read","input":{"path":"b"}}]"#;

fn scope(cache: &Arc<ReplayCache>) -> Scope {
    let (_, snapshot) = cache.get("k", Instant::now());
    Scope {
        cache: cache.clone(),
        key: "k".into(),
        snapshot,
        applied: false,
        recovered: AtomicBool::new(false),
    }
}

#[test]
fn sessions_keep_distinct_turns_and_writes_need_the_read_generation() {
    let cache = Arc::new(ReplayCache::default());
    let first = scope(&cache);
    first.store(TURN_A.as_bytes());
    // A stale scope (read before the write) cannot append or clear.
    first.store(TURN_B.as_bytes());
    first.clear();
    assert_eq!(cache.get("k", Instant::now()).0.len(), 1);
    scope(&cache).store(TURN_B.as_bytes());
    // An equal turn (key order differs) is not appended twice.
    scope(&cache).store(
        br#"[{"signature":"sig-a","type":"thinking","thinking":"a"},{"type":"tool_use","name":"read","id":"toolu_a","input":{"path":"a"}}]"#,
    );
    let contents = cache.get("k", Instant::now()).0;
    assert_eq!(
        contents.iter().map(|c| &**c).collect::<Vec<_>>(),
        [TURN_A.as_bytes(), TURN_B.as_bytes()]
    );
    // Content without signed thinking plus a tool call clears the session.
    scope(&cache).store(br#"[{"type":"text","text":"done"}]"#);
    assert!(cache.get("k", Instant::now()).0.is_empty());
}

#[test]
fn expired_entries_are_swept_and_their_generations_stop_accepting_writes() {
    let cache = Arc::new(ReplayCache::default());
    let start = Instant::now();
    let (_, snapshot) = cache.get("k", start);
    assert!(cache.append_at("k", snapshot, TURN_A.as_bytes(), start));
    let (_, pending) = cache.get("k", start);
    // Past the TTL and a sweep interval, a write from the old read is rejected.
    let later = start + TTL + SWEEP_INTERVAL + Duration::from_secs(1);
    assert!(!cache.append_at("k", pending, TURN_B.as_bytes(), later));
    assert!(cache.lock().entries.is_empty());
    assert_eq!(cache.lock().total, 0);
}

#[test]
fn the_gate_classifies_credentials_like_go_auth_kind() {
    let credential = |attrs: &[(&str, &str)], meta: serde_json::Value| {
        let mut c = crate::credentials::from_document(
            std::path::Path::new("/a"),
            std::path::Path::new("/a/c.json"),
            meta.as_object().unwrap().clone(),
        )
        .unwrap()
        .unwrap();
        c.attributes = attrs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        c
    };

    assert!(auth_kind_is_api_key(&credential(
        &[("api_key", "k")],
        serde_json::json!({"type":"claude"})
    )));
    assert!(!auth_kind_is_api_key(&credential(
        &[("api_key", "k")],
        serde_json::json!({"type":"claude","auth_kind":"oauth"})
    )));
    assert!(auth_kind_is_api_key(&credential(
        &[("auth_kind", "weird"), ("api_key", "k")],
        serde_json::json!({"type":"claude"})
    )));
    assert!(!auth_kind_is_api_key(&credential(
        &[("auth_kind", "OAuth2"), ("api_key", "k")],
        serde_json::json!({"type":"claude"})
    )));
    assert!(!auth_kind_is_api_key(&credential(
        &[],
        serde_json::json!({"type":"claude","api_key":"meta-only"})
    )));
}

#[test]
fn only_classified_upstream_rejections_clear() {
    use crate::exec::{ExecError, FailureScope};
    let classified = |status| ExecError::local(status, FailureScope::Request, "rejected");
    assert!(upstream_rejects(&classified(400)));
    assert!(upstream_rejects(&classified(422)));
    assert!(!upstream_rejects(&classified(429)));
    assert!(!upstream_rejects(&classified(500)));
    // A Fast request's direct 400 is answered as sent and keeps the cache.
    let mut direct = classified(400);
    direct.direct = true;
    assert!(!upstream_rejects(&direct));
}

#[test]
fn a_session_keeps_at_most_64_turns() {
    let cache = Arc::new(ReplayCache::default());
    for i in 0..70 {
        scope(&cache).store(TURN_A.replace("toolu_a", &format!("toolu_{i}")).as_bytes());
    }
    let contents = cache.get("k", Instant::now()).0;
    assert_eq!(contents.len(), MAX_TURNS_PER_SESSION);
    assert!(
        String::from_utf8_lossy(&contents[0]).contains("toolu_6\""),
        "the oldest turns are dropped first"
    );
}

#[test]
fn model_family_hashes_the_credential_identity() {
    let credential = crate::credentials::from_document(
        std::path::Path::new("/a"),
        std::path::Path::new("/a/c.json"),
        serde_json::json!({"type":"claude"}).as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap();
    let digest = Sha256::digest(credential.id.as_bytes());
    let prefix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        model_family(&credential, "k", "", "claude-x"),
        format!("claude:{prefix}:claude-x")
    );
    assert_eq!(model_family(&credential, "k", "", " "), "");
}

/// A multi-megabyte session id is kept as a digest, and the byte total counts the key.
#[test]
fn a_session_of_any_length_costs_a_fixed_key() {
    let mut credential = crate::credentials::from_document(
        std::path::Path::new("/a"),
        std::path::Path::new("/a/c.json"),
        serde_json::json!({"type":"claude"}).as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap();
    credential.attributes = [("api_key".into(), "k".into())].into_iter().collect();
    let gate = Gate {
        credential: &credential,
        api_key: "k",
        base_url: "",
        base_model: "claude-x",
        is_compat: true,
        oauth_token: false,
    };
    let body = format!(r#"{{"prompt_cache_key":"{}","messages":[]}}"#, "s".repeat(8 << 20));
    let headers = http::HeaderMap::new();
    let input = super::super::Input {
        headers: &headers,
        original_body: body.as_bytes(),
        body: body.as_bytes(),
        source_format: crate::format::Format::Claude,
        client_format: crate::format::Format::Claude,
        transformed: false,
        model: "claude-x",
        requested_model: "claude-x",
        request_path: "",
        principal: "caller",
        session: None,
        derived_session: None,
        execution_session: None,
        stream: false,
        compaction: false,
    };
    let cache = Arc::new(ReplayCache::default());
    let (scope, restored) = prepare(&cache, &gate, &input).expect("replay applies");
    assert!(restored.is_none());
    assert_eq!(scope.key.len(), 64);
    assert_eq!(cache.lock().total, 64);
    scope.store(TURN_A.as_bytes());
    assert_eq!(cache.lock().total, 64 + TURN_A.len());
}

#[test]
fn append_preserves_a_newer_read_timestamp() {
    let cache = ReplayCache::default();
    let start = Instant::now();
    let (_, snapshot) = cache.get("k", start);
    assert!(cache.append_at("k", snapshot, TURN_A.as_bytes(), start));
    let (_, pending) = cache.get("k", start);
    // A read refreshes recency without invalidating the pending append.
    let later = start + Duration::from_secs(1);
    cache.get("k", later);
    assert!(cache.append_at("k", pending, TURN_B.as_bytes(), start));
    let inner = cache.lock();
    assert_eq!(inner.entries["k"].at, later);
    assert_eq!(inner.entries["k"].contents.len(), 2);
}

#[test]
fn appending_past_the_byte_limit_evicts_the_oldest_turn() {
    let cache = ReplayCache::default();
    let now = Instant::now();
    let mut large = TURN_A.as_bytes().to_vec();
    large.resize(MAX_BYTES_PER_SESSION, b' ');
    let (_, first) = cache.get("k", now);
    assert!(cache.append_at("k", first, &large, now));
    let (_, second) = cache.get("k", now);
    assert!(cache.append_at("k", second, TURN_B.as_bytes(), now));
    let (contents, _) = cache.get("k", now);
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0].as_ref(), TURN_B.as_bytes());
    assert_eq!(cache.lock().total, 1 + TURN_B.len());
}
