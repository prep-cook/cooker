//! Hints on registered models.

use super::*;

#[test]
fn registered_models_carry_the_hints_through_aliases_and_prefixes() {
    // TestAntigravityAsyncProbe_AppliesCapabilitiesToAliasedAndPrefixedModels, on models
    // the static catalog does not flag.
    let cfg = Config::parse(
        "oauth:\n  model-alias:\n    antigravity:\n      - name: claude-sonnet-4-6\n        alias: aliased-sonnet\n      - name: gpt-oss-120b-medium\n        alias: google/oss\n        fork: true\n",
    )
    .unwrap();
    let mut c = credential("ag-alias-registry", "ya29", &[]);
    c.attributes.insert("prefix".into(), "my-prefix".into());
    let aliases = crate::registry::dynamic::global_aliases(&cfg);
    let flagged = || -> HashSet<String> {
        crate::registry::dynamic::models_for(&cfg, &aliases, &c, 0)
            .into_iter()
            .filter(|m| m.supports_web_search)
            .map(|m| m.id)
            .collect()
    };
    let before = flagged();
    assert!(crate::registry::dynamic::set_web_search_hints(
        &c.id,
        ids(&["claude-sonnet-4-6", "gpt-oss-120b-medium"])
    ));
    assert!(!crate::registry::dynamic::set_web_search_hints(
        &c.id,
        ids(&["claude-sonnet-4-6", "gpt-oss-120b-medium"])
    ));
    let added: HashSet<String> = flagged().difference(&before).cloned().collect();
    assert_eq!(
        added,
        ids(&[
            "aliased-sonnet",
            "my-prefix/aliased-sonnet",
            "google/oss",
            "my-prefix/google/oss",
            "gpt-oss-120b-medium",
            "my-prefix/gpt-oss-120b-medium",
        ])
    );
    assert!(crate::registry::dynamic::set_web_search_hints(&c.id, Hints::new()));
    assert_eq!(flagged(), before);
}

#[tokio::test]
async fn registration_probes_each_new_revision_once() {
    let up = upstream(|_| Reply::Answer(200, r#"{"webSearchModelIds":["CLAUDE-SONNET-4-6"]}"#)).await;
    let probes = Arc::new(Probes::default());
    let cfg = Config::default();
    let mut c = credential("ag-registration", "ya29.registration", &[("base_url", &up.base)]);
    c.provider = crate::antigravity::PROVIDER.into();
    let mut disabled = credential("ag-disabled", "ya29.disabled", &[("base_url", &up.base)]);
    disabled.provider = crate::antigravity::PROVIDER.into();
    disabled.disabled = true;
    let creds = vec![Arc::new(c.clone()), Arc::new(disabled)];
    let generation = crate::registry::dynamic::capabilities_generation();
    probes.registered(&GoClients::new(Default::default()), &creds, &cfg);
    probes.registered(&GoClients::new(Default::default()), &creds, &cfg);
    let flagged = || {
        crate::registry::dynamic::models_for(&cfg, &HashMap::new(), &c, 0)
            .into_iter()
            .any(|m| m.id == "claude-sonnet-4-6" && m.supports_web_search)
    };
    for _ in 0..200 {
        if flagged() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(flagged());
    assert!(crate::registry::dynamic::capabilities_generation() > generation);
    // The same revision is not probed again; the shared cache would answer anyway.
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    // A refreshed token within the cache time sends nothing.
    let mut refreshed = c.clone();
    refreshed.revision += 1;
    refreshed
        .metadata
        .insert("access_token".into(), "ya29.refreshed".into());
    probes.registered(&GoClients::new(Default::default()), &[Arc::new(refreshed)], &cfg);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    assert!(flagged());
    // A credential that left the set loses its hints.
    probes.registered(&GoClients::new(Default::default()), &[], &cfg);
    assert!(!flagged());
}

#[tokio::test]
async fn a_stale_probe_never_replaces_a_newer_one() {
    // TestAntigravityAsyncProbe_DiscardsStaleProbeWhenAuthReRegistered: the probe of an
    // older revision finishes last and is dropped.
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = gate.clone();
    let old =
        upstream(move |_| Reply::Gated(held.clone(), 200, r#"{"webSearchModelIds":["gpt-oss-120b-medium"]}"#)).await;
    let new = upstream(|_| Reply::Answer(200, r#"{"webSearchModelIds":["claude-sonnet-4-6"]}"#)).await;
    let probes = Arc::new(Probes::default());
    let cfg = Config::default();
    let mut c = credential("ag-stale-probe", "ya29.stale", &[("base_url", &old.base)]);
    c.provider = crate::antigravity::PROVIDER.into();
    probes.registered(&GoClients::new(Default::default()), &[Arc::new(c.clone())], &cfg);
    for _ in 0..500 {
        if old.hits.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    c.revision += 1;
    c.attributes.insert("base_url".into(), new.base.clone());
    probes.registered(&GoClients::new(Default::default()), &[Arc::new(c.clone())], &cfg);
    let flagged = |id: &str| {
        crate::registry::dynamic::models_for(&cfg, &HashMap::new(), &c, 0)
            .into_iter()
            .any(|m| m.id == id && m.supports_web_search)
    };
    for _ in 0..500 {
        if flagged("claude-sonnet-4-6") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(flagged("claude-sonnet-4-6"));
    gate.notify_one();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(flagged("claude-sonnet-4-6") && !flagged("gpt-oss-120b-medium"));
    probes.registered(&GoClients::new(Default::default()), &[], &cfg);
}

/// Waits up to a second for `done`.
async fn until(done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the probe never landed");
}

#[tokio::test]
async fn a_failed_probe_keeps_the_mark_and_a_new_proxy_probes_again() {
    let up = upstream(|_| Reply::Answer(200, r#"{"webSearchModelIds":["claude-sonnet-4-6"]}"#)).await;
    let failing = upstream(|_| Reply::Answer(500, "")).await;
    let proxy = upstream(|_| Reply::Answer(200, r#"{"webSearchModelIds":["gpt-oss-120b-medium"]}"#)).await;
    let probes = Arc::new(Probes::default());
    let clients = GoClients::new(Default::default());
    let cfg = Config::default();
    let mut c = credential("ag-failed-probe", "ya29.failed", &[("base_url", &up.base)]);
    c.provider = crate::antigravity::PROVIDER.into();
    let flagged = |c: &Credential, id: &str| {
        crate::registry::dynamic::models_for(&cfg, &HashMap::new(), c, 0)
            .into_iter()
            .any(|m| m.id == id && m.supports_web_search)
    };
    probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
    until(|| flagged(&c, "claude-sonnet-4-6")).await;

    c.revision += 1;
    c.attributes.insert("base_url".into(), failing.base.clone());
    probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
    until(|| failing.hits.load(Ordering::SeqCst) == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(flagged(&c, "claude-sonnet-4-6"));

    // The same revision under another global proxy.
    let proxied = Config::parse(&format!("requests: {{proxy-url: '{}'}}\n", proxy.base)).unwrap();
    probes.registered(&clients, &[Arc::new(c.clone())], &proxied);
    until(|| flagged(&c, "gpt-oss-120b-medium")).await;
    assert_eq!(proxy.hits.load(Ordering::SeqCst), 1);
    probes.registered(&clients, &[], &cfg);
}
