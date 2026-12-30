//! Account model discovery and its registry effects.

use super::*;
use crate::registry::dynamic::Registry;

const SONNET_ANSWER: &str = r#"{"models":{"claude-sonnet-4-6":{}},"webSearchModelIds":["claude-sonnet-4-6"]}"#;
const OSS_ANSWER: &str = r#"{"models":{"gpt-oss-120b-medium":{}},"webSearchModelIds":["gpt-oss-120b-medium"]}"#;
const FREE: &str = r#"{
    "models": {
        "gemini-3.1-flash-lite":{"quotaInfo":{},"model":"gemini-3.1-flash-lite","apiProvider":"google"},
        "tab_jump_flash_lite_preview":{},
        "gemini-4-hydrogen-sonar":{},
        "gemini-2.5-flash-lite":{},
        "claude-opus-5-5-disabled":{"disabled":true},
        "claude-sonnet-5-5-disabled":{"disabled":true},
        "tab_flash_lite_preview":{},
        "gemini-2.5-flash-thinking":{},
        "gemini-3-flash":{},
        "gemini-nano-banana-3":{},
        "gemini-2.5-flash":{},
        "gemini-3.8-flash-tiered":{},
        "gemini-3.5-flash-lite":{"disabled":false},
        "gemini-3.1-flash-image":{}
    },
    "tieredModelIds":{}
}"#;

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
    let names = ["claude-sonnet-4-6", "gpt-oss-120b-medium"];
    assert!(set_antigravity_models(
        &c.id,
        Some((AccountId::of(&c), models(&names, &names)))
    ));
    assert!(!set_antigravity_models(
        &c.id,
        Some((AccountId::of(&c), models(&names, &names)))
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
    assert!(set_antigravity_models(&c.id, None));
    assert_eq!(flagged(), before);
}

#[tokio::test]
async fn registration_probes_each_new_revision_once() {
    let up = upstream(|_| {
        Reply::Answer(
            200,
            r#"{"models":{"claude-sonnet-4-6":{}},"webSearchModelIds":["CLAUDE-SONNET-4-6"]}"#,
        )
    })
    .await;
    let probes = Arc::new(Probes::default());
    let cfg = Config::default();
    let mut c = credential("ag-registration", "ya29.registration", &[("base_url", &up.base)]);
    c.metadata.insert("refresh_token".into(), "fake-stable-refresh".into());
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
    // The same revision is not probed again.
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
    let old = upstream(move |_| Reply::Gated(held.clone(), 200, OSS_ANSWER)).await;
    let new = upstream(|_| Reply::Answer(200, SONNET_ANSWER)).await;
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
    let up = upstream(|_| Reply::Answer(200, SONNET_ANSWER)).await;
    let failing = upstream(|_| Reply::Answer(500, "")).await;
    let proxy = upstream(|_| Reply::Answer(200, OSS_ANSWER)).await;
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

#[tokio::test]
async fn each_account_lists_and_routes_only_its_available_builtin_models() {
    const PAID: &str = r#"{"models":{
        "gemini-4-hydrogen-xhigh":{}, "gemini-4-carbon-high":{},
        "claude-sonnet-4-6":{"disabled":true}, "gemini-3.8-flash":{}
    },"webSearchModelIds":["gemini-4-carbon-high","claude-sonnet-4-6"]}"#;
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = gate.clone();
    let up = upstream(move |authorization| match authorization {
        "Bearer free" => Reply::Gated(held.clone(), 200, FREE),
        "Bearer paid" => Reply::Answer(200, PAID),
        _ => Reply::Answer(401, ""),
    })
    .await;
    let probes = Arc::new(Probes::default());
    let clients = GoClients::new(Default::default());
    let cfg = Config::default();
    let free = Arc::new(credential("ag-free-models", "free", &[("base_url", &up.base)]));
    let paid = Arc::new(credential("ag-paid-models", "paid", &[("base_url", &up.base)]));
    let creds = [free.clone(), paid.clone()];
    let registry = || Registry::build(&cfg, &creds);
    probes.registered(&clients, &creds, &cfg);
    until(|| registry().client_models(&paid.id).count() == 2).await;
    assert_eq!(
        registry().client_models(&free.id).count(),
        15,
        "the answer is still pending"
    );
    gate.notify_one();
    until(|| registry().client_models(&free.id).count() == 5).await;
    let registry = registry();
    let free_models = [
        LITE,
        "gemini-3-flash",
        "gemini-3.8-flash-tiered",
        "gemini-3.5-flash-lite",
        "gemini-3.1-flash-image",
    ];
    let paid_models = ["gemini-4-hydrogen-xhigh", "gemini-4-carbon-high"];
    for (login, offered, other) in [
        (&free, free_models.as_slice(), paid_models.as_slice()),
        (&paid, &paid_models, &free_models),
    ] {
        assert_eq!(
            registry.client_models(&login.id).collect::<HashSet<_>>(),
            offered.iter().copied().collect()
        );
        for model in offered {
            assert!(registry.client_supports(&login.id, model));
            assert_eq!(registry.providers(model), ["antigravity"]);
        }
        for model in other {
            assert!(!registry.client_supports(&login.id, model));
        }
    }
    assert!(registry.providers("claude-sonnet-4-6").is_empty());
    assert!(registry.providers("gemini-2.5-flash").is_empty());
    assert!(
        registry
            .client_model(&paid.id, "gemini-4-carbon-high")
            .unwrap()
            .supports_web_search
    );
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn failed_answers_keep_the_list_until_a_refresh_succeeds() {
    let answered = AtomicUsize::new(0);
    let up = upstream(move |_| match answered.fetch_add(1, Ordering::SeqCst) {
        0 | 2 => Reply::Answer(500, ""),
        1 => Reply::Answer(200, SONNET_ANSWER),
        3 => Reply::Answer(200, r#"{"models":{},"webSearchModelIds":["gpt-oss-120b-medium"]}"#),
        _ => Reply::Answer(200, r#"{"models":{"gpt-oss-120b-medium":{}}}"#),
    })
    .await;
    let (capabilities, now) = clock();
    let probes = Arc::new(Probes {
        capabilities,
        ..Probes::default()
    });
    let cfg = Config::default();
    let clients = GoClients::new(Default::default());
    let mut c = credential("ag-models-refresh", "ya29.refresh", &[("base_url", &up.base)]);
    let key = ProbeKey::new(&c, "", 0);
    let listed = |c: &Credential| Registry::build(&cfg, &[Arc::new(c.clone())]);
    for (elapsed, expected) in [
        (0, None),
        (60, Some("claude-sonnet-4-6")),
        (300, None),
        (60, None),
        (60, Some("gpt-oss-120b-medium")),
    ] {
        advance(&now, elapsed);
        c.revision += 1;
        probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
        until(|| probes.capabilities.cached(&key, probes.capabilities.now()).is_some()).await;
        let kept = match (c.revision, expected) {
            (1, _) => {
                assert_eq!(listed(&c).client_models(&c.id).count(), 15);
                continue;
            }
            (_, Some(model)) => {
                until(|| listed(&c).client_supports(&c.id, model) && listed(&c).client_models(&c.id).count() == 1)
                    .await;
                model
            }
            _ => "claude-sonnet-4-6",
        };
        let registry = listed(&c);
        assert_eq!(registry.client_models(&c.id).collect::<Vec<_>>(), [kept]);
        assert_eq!(
            registry.client_model(&c.id, kept).unwrap().supports_web_search,
            kept == "claude-sonnet-4-6"
        );
    }
    assert_eq!(up.hits.load(Ordering::SeqCst), 5);
    probes.registered(&clients, &[], &cfg);
}

#[test]
fn an_answer_without_a_known_model_keeps_the_builtin_list() {
    let c = Arc::new(credential("ag-unknown-models", "t", &[]));
    let listed = || {
        Registry::build(&Config::default(), std::slice::from_ref(&c))
            .client_models(&c.id)
            .count()
    };
    let all = listed();
    for (available, count) in [(["tab_flash_lite_preview"], all), (["gemini-3-flash"], 1)] {
        set_antigravity_models(&c.id, Some((AccountId::of(&c), models(&available, &[]))));
        assert_eq!(listed(), count, "{available:?}");
    }
    set_antigravity_models(&c.id, None);
}

#[tokio::test]
async fn replacing_an_account_does_not_reuse_its_old_list() {
    let up = upstream(|authorization| match authorization {
        "Bearer first" => Reply::Answer(200, SONNET_ANSWER),
        "Bearer second" => Reply::Answer(200, OSS_ANSWER),
        _ => Reply::Answer(401, ""),
    })
    .await;
    let probes = Arc::new(Probes::default());
    let cfg = Config::default();
    let clients = GoClients::new(Default::default());
    let mut c = credential("ag-replaced-account", "first", &[("base_url", &up.base)]);
    let listed = |c: &Credential| {
        crate::registry::dynamic::models_for(&cfg, &HashMap::new(), c, 0)
            .into_iter()
            .map(|m| m.id)
            .collect::<Vec<_>>()
    };
    probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
    until(|| listed(&c) == ["claude-sonnet-4-6"]).await;
    c.revision += 1;
    c.metadata.insert("access_token".into(), "second".into());
    assert_eq!(listed(&c).len(), 15);
    probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
    until(|| listed(&c) == ["gpt-oss-120b-medium"]).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    probes.registered(&clients, &[], &cfg);
}
