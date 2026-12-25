//! Public names: aliases, pools and account prefixes.

use super::*;

#[test]
fn public_alias_sends_the_targets_own_model_name() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let service = serve(&two(ROUND_ROBIN, &a, &b), 1000);
    for n in 0..10 {
        let reply = ask(&service, "fast", None, n);
        assert_done(&reply);
    }
    let sent = sent_models(&b);
    assert!(!sent.is_empty(), "B served some of the requests");
    assert!(sent.iter().all(|m| m == "model-b"), "{sent:?}");
}

/// The `model` of every streamed chunk.
fn data_models(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|chunk| chunk["model"].as_str().map(str::to_owned))
        .collect()
}

/// A force-mapped alias is the model the client sees, streamed and buffered; without
/// `force-mapping` the upstream's own model reaches the client.
#[test]
fn force_mapped_alias_is_the_response_model_the_client_sees() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let forced = entry("up-a", &a, &[KEY_A], &[("model-a", Some("fast"))], &[]).replace(
        "          alias: fast\n",
        "          alias: fast\n          force-mapping: true\n",
    );
    let plain = entry("up-b", &b, &[KEY_B], &[("model-b", Some("slow"))], &[]);
    let service = serve(&upstreams(&[forced, plain]), 1000);

    let reply = ask(&service, "fast", None, 1);
    assert_done(&reply);
    let models = data_models(&reply.body);
    assert!(!models.is_empty() && models.iter().all(|m| m == "fast"), "{models:?}");
    assert_eq!(sent_models(&a), ["model-a"]);

    let buffered = json!({"model":"fast","messages":[{"role":"user","content":"question 2"}]}).to_string();
    let reply = post_with(service.port, Some(CLIENT_KEY), &[], &buffered);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["model"], "fast", "{}", reply.body);

    let reply = ask(&service, "slow", None, 3);
    assert_done(&reply);
    let models = data_models(&reply.body);
    assert!(
        !models.is_empty() && models.iter().all(|m| m == "up-model"),
        "{models:?}"
    );
}

#[test]
fn alias_pool_rotates_the_upstream_model() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let pool = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a1", Some("fast")), ("model-a2", Some("fast"))],
        &[],
    );
    let other = entry("up-b", &b, &[KEY_B], &[("model-b", Some("other"))], &[]);
    let service = serve(&upstreams(&[pool, other]), 1000);
    for n in 0..4 {
        assert_done(&ask(&service, "fast", None, n));
    }
    let sent = sent_models(&a);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(
        sent.iter().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from(["model-a1".to_owned(), "model-a2".to_owned()])
    );
    assert!(
        sent.windows(2).all(|w| w[0] != w[1]),
        "turns through the pool: {sent:?}"
    );
    assert!(b.seen().is_empty());
}

#[test]
fn account_prefix_limits_the_target_set() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let prefixed = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("prefix", "team-b")],
    );
    let service = serve(&format!("{ROUND_ROBIN}{}", upstreams(&[up_a(&a), prefixed])), 1000);
    // The bare name still reaches both targets.
    for n in 0..10 {
        assert_done(&ask(&service, "fast", None, n));
    }
    assert!(!a.seen().is_empty() && !b.seen().is_empty());
    let a_count = a.seen().len();
    // The prefixed name reaches B only.
    for n in 10..20 {
        assert_eq!(served_by(&service, &[&a, &b], "team-b/fast", None, n), 1);
    }
    // B fails: the request stays in scope, and while B cools the answer is local: B's own 429,
    // then 503 `auth_not_found` naming only B, without Retry-After.
    b.push(Reply::Json(429, SLOW_DOWN.into()));
    let reply = ask(&service, "team-b/fast", None, 20);
    assert_eq!(reply.status, 429, "{}", reply.body);
    let reply = ask(&service, "team-b/fast", None, 21);
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert_eq!(
        reply.json()["error"]["message"],
        "auth_not_found: no auth available (providers=openai-compatible-up-b, model=team-b/fast)",
        "{}",
        reply.body
    );
    assert!(header(&reply.head, "retry-after").is_none(), "{}", reply.head);
    assert_eq!(a.seen().len(), a_count, "A never received a prefixed request");
}

#[test]
fn force_model_prefix_hides_the_bare_name() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let prefixed = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("prefix", "team-b")],
    );
    let routing = "routing:\n  force-model-prefix: true\n";
    let service = serve(&format!("{routing}{}", upstreams(&[up_a(&a), prefixed])), 1000);
    for n in 0..10 {
        assert_eq!(served_by(&service, &[&a, &b], "fast", None, n), 0);
    }
    for n in 10..15 {
        assert_eq!(served_by(&service, &[&a, &b], "team-b/fast", None, n), 1);
    }
    assert!(sent_models(&b).iter().all(|m| m == "model-b"));
}
