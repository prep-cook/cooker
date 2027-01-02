//! Loopback directories for account sign-ins.

use super::*;
use crate::registry::dynamic::{Registry, account_model_listing, global_aliases};
use serde_json::json;

const CODEX: &str = r#"{"models":[
    {"slug":"gpt-6.3-astra","visibility":"list","supported_in_api":true},
    {"slug":"gpt-6.2-astra","visibility":"list"},{"slug":"gpt-6.2-sol","visibility":"list"},
    {"slug":"gpt-6.1-terra","visibility":"list"},{"slug":"gpt-6.1-sol","visibility":"list"},
    {"slug":"gpt-6-astra","visibility":"list"},{"slug":"gpt-6-sol","visibility":"list"},
    {"slug":"gpt-6-luna","visibility":"list"},{"slug":"gpt-5.6-luna","visibility":"list"},
    {"slug":"gpt-reserve","visibility":"hide"},{"slug":"codex-auto-review","visibility":"hide"}
]}"#;
const API: &str = r#"{"data":[
    {"id":"grok-4.20-0309-non-reasoning"},{"id":"grok-4.20-0309-reasoning"},
    {"id":"grok-4.20-multi-agent-0309"},{"id":"grok-4.3"},{"id":"grok-4.5"},
    {"id":"grok-4.6","aliases":["grok-4.6-latest"]},{"id":"grok-4.7"},{"id":"grok-imagine-image"},
    {"id":"grok-imagine-image-2.0"},{"id":"grok-imagine-video"},
    {"id":"grok-imagine-video-1.5","aliases":["grok-imagine-video-1.5-preview","alias-only"]},
    {"id":"grok-imagine-video-1.5-lite"},{"id":"grok-next","created":123,"owned_by":"team"}
]}"#;
const CHAT: &str = r#"{"data":[{"model":"grok-4.7"},{"model":"grok-4.7-build-fast"},
    {"model":"grok-4.6"},{"model":"grok-4.5"},{"model":"grok-next","name":"Next","context_window":45000,"reasoning_efforts":[{"value":"high"}]}]}"#;

fn login(provider: &str, id: &str, base: &str) -> Credential {
    crate::credentials::from_document(
        std::path::Path::new("/fixture"),
        &std::path::Path::new("/fixture").join(id),
        json!({"type":provider, "access_token":id, "account_id":id, "plan_type":"plus",
            "auth_kind":"oauth", "base_url":base})
        .as_object()
        .unwrap()
        .clone(),
    )
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn codex_lists_only_named_models_and_plan_images() {
    let up = upstream(|_| Reply::Answer(200, CODEX)).await;
    let c = Arc::new(login("codex", "probe-plus.json", &up.base));
    let probes = Arc::new(Probes::new(CACHE_TTL));
    let cfg = Arc::new(Config::default());
    let creds = std::slice::from_ref(&c);
    let registry = || Registry::build(&cfg, creds);
    assert!(registry().client_supports(&c.id, "gpt-5.6-sol"));
    let clients = executors();
    probes.registered(&clients, creds, &cfg);
    until(|| !registry().client_supports(&c.id, "gpt-5.6-sol")).await;
    let r = registry();
    let mut expected = ids(&[
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6.1-sol",
        "gpt-6-astra",
        "gpt-6-sol",
        "gpt-6-luna",
        "gpt-5.6-luna",
        "codex-auto-review",
    ]);
    expected.extend(crate::codex_images::MODELS.map(|(id, _)| id.into()));
    assert_eq!(
        r.client_models(&c.id).map(str::to_owned).collect::<HashSet<_>>(),
        expected
    );
    assert!(r.client_model(&c.id, "gpt-6.3-astra").unwrap().thinking.is_some());
    let picture = r.client_model(&c.id, "gpt-image-2.6").unwrap();
    assert_eq!(picture.supported_input_modalities, ["text", "image"]);
    assert_eq!(picture.supported_output_modalities, ["image"]);
    let request = lock(&up.last).to_ascii_lowercase();
    assert!(request.starts_with("get /models?client_version=99.99.99 "), "{request}");
    let agent = crate::codex_request::USER_AGENT.to_ascii_lowercase();
    assert!(request.contains(&format!("user-agent: {agent}\r\n")));
    assert!(request.contains("chatgpt-account-id: probe-plus.json\r\n"));
    assert!(request.contains("authorization: bearer probe-plus.json\r\n"));
    assert!(request.contains("originator: codex-tui\r\n"));
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn codex_refreshes_without_a_revision_and_limits_fast_retries() {
    let count = AtomicUsize::default();
    let up = upstream(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0..=3 => Reply::Answer(500, ""),
        4 => Reply::Answer(200, CODEX),
        _ => Reply::Answer(200, r#"{"models":[{"slug":"gpt-next","visibility":"list"}]}"#),
    })
    .await;
    const INTERVAL: u64 = 3 * 3600;
    let (capabilities, now) = clock();
    let probes = Arc::new(Probes {
        capabilities,
        ..Probes::new(Duration::from_secs(INTERVAL))
    });
    let cfg = Arc::new(Config::default());
    let clients = executors();
    let c = Arc::new(login("codex", "probe-periodic.json", &up.base));
    let creds = std::slice::from_ref(&c);
    let probe = || probes.registered(&clients, creds, &cfg);
    let listed = |id| Registry::build(&cfg, creds).client_supports(&c.id, id);
    let key = ProbeKey::new(&c, "", 0);
    probe();
    for (i, wait) in [60, 60, 60, INTERVAL, INTERVAL].into_iter().enumerate() {
        until(|| probes.capabilities.cached(&key, probes.capabilities.now()).is_some()).await;
        assert_eq!(up.hits.load(Ordering::SeqCst), i + 1);
        assert_eq!(listed("gpt-5.6-sol"), i < 4);
        assert!(!listed("gpt-next"));
        advance(&now, wait - 1);
        probe();
        assert_eq!(probes.next.load(Ordering::Relaxed), i as u64 + 1);
        advance(&now, 1);
        probe();
        assert_eq!(probes.next.load(Ordering::Relaxed), i as u64 + 2);
    }
    until(|| listed("gpt-next")).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 6);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn xai_cached_answer_does_not_postpone_refresh() {
    let count = AtomicUsize::default();
    let up = upstream(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => Reply::Answer(200, API),
        _ => Reply::Answer(200, CHAT),
    })
    .await;
    let (capabilities, now) = clock();
    let probes = Arc::new(Probes {
        capabilities,
        ..Probes::new(CACHE_TTL)
    });
    let cfg = Arc::new(Config::default());
    let clients = executors();
    let mut c = login("xai", "probe-cached.json", &up.base);
    let probe = |c: &Credential| probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
    let fast =
        |c: &Credential| Registry::build(&cfg, &[Arc::new(c.clone())]).client_supports(&c.id, "grok-4.7-build-fast");
    probe(&c);
    until(|| !fast(&c)).await;
    advance(&now, 100);
    c.revision += 1;
    probe(&c);
    until(|| lock(&probes.seen)[&c.id].due.is_some()).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    advance(&now, 200);
    probe(&c);
    until(|| fast(&c)).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn xai_unites_api_and_chat_but_keeps_aliases_out_of_the_list() {
    let api = upstream(|_| Reply::Answer(200, API)).await;
    let chat = upstream(|_| Reply::Answer(200, CHAT)).await;
    let c = Arc::new(login("xai", "probe-grok.json", ""));
    let query = |chat: String| {
        let (c, api) = (c.clone(), api.base.clone());
        async move { discovery::xai_lists(&client(), &c, "fake-token", &api, Some(&chat)).await }
    };
    let answer = query(chat.base.clone()).await.unwrap();
    for (up, cli) in [(&api, false), (&chat, true)] {
        let head = lock(&up.last).to_ascii_lowercase();
        assert!(head.starts_with("get /models "));
        assert!(head.contains("authorization: bearer fake-token\r\n"));
        assert_eq!(head.contains("x-xai-token-auth: xai-grok-cli\r\n"), cli);
    }
    set_probed_models(&c.id, Some((AccountId::of(&c), Arc::new(answer))));
    let r = Registry::build(&Config::default(), std::slice::from_ref(&c));
    for id in [
        "grok-4.7-build-fast",
        "grok-4.3",
        "grok-tts",
        "grok-voice-tts-1.0",
        "grok-stt",
        "grok-imagine-image-quality",
    ] {
        assert!(r.client_supports(&c.id, id), "{id}");
    }
    for id in [
        "grok-build-0.1",
        "grok-3-mini",
        "grok-3-mini-fast",
        "grok-composer-2.5-fast",
        "alias-only",
        "grok-4.6-latest",
        "grok-imagine-video-1.5-preview",
    ] {
        assert!(!r.client_supports(&c.id, id), "{id}");
    }
    assert_eq!(r.discovered_alias("grok-4.6-latest(high)"), Some("grok-4.6"));
    assert_eq!(r.discovered_alias("alias-only"), Some("grok-imagine-video-1.5"));
    assert_eq!(
        r.discovered_alias("grok-imagine-video-1.5-preview"),
        Some("grok-imagine-video-1.5")
    );
    let new = r.client_model(&c.id, "grok-next").unwrap();
    assert_eq!(new.display_name, "Next");
    assert_eq!(new.context_length, 45000);
    assert_eq!(new.created, 123);
    assert_eq!(new.owned_by, "team");
    assert_eq!(new.thinking.as_ref().unwrap().levels, ["high"]);
    set_probed_models(&c.id, None);
    let empty = upstream(|_| Reply::Answer(200, r#"{"data":[]}"#)).await;
    assert_eq!(query(empty.base).await, Err(ProbeError::NoReadableEntries));
}

#[tokio::test]
async fn xai_late_directory_cannot_replace_newer_aliases() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = gate.clone();
    let old = upstream(move |_| Reply::Gated(held.clone(), 200, API)).await;
    let new = upstream(|_| Reply::Answer(200, r#"{"data":[{"id":"grok-4.6","aliases":["current"]}]}"#)).await;
    let clients = executors();
    let probes = Arc::new(Probes::new(CACHE_TTL));
    let cfg = Arc::new(Config::default());
    let mut c = login("xai", "probe-late-xai.json", &old.base);
    let key = ProbeKey::new(&c, "", 0);
    let probe = |c: &Credential| probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
    probe(&c);
    until(|| old.hits.load(Ordering::SeqCst) == 1).await;
    c.revision += 1;
    c.attributes.insert("base_url".into(), new.base.clone());
    probe(&c);
    let registry = || Registry::build(&cfg, &[Arc::new(c.clone())]);
    until(|| registry().discovered_alias("current").is_some()).await;
    gate.notify_one();
    until(|| probes.capabilities.cached(&key, probes.capabilities.now()).is_some()).await;
    assert_eq!(registry().discovered_alias("current"), Some("grok-4.6"));
    assert_eq!(registry().discovered_alias("grok-4.6-latest"), None);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn custom_xai_base_uses_one_directory_per_login_before_aliases_and_exclusions() {
    let up = routed(|auth, path| match (auth, path) {
        ("Bearer probe-api.json", "/custom/models") => Reply::Answer(200, API),
        ("Bearer probe-chat.json", "/custom/models") => Reply::Answer(200, CHAT),
        _ => Reply::Answer(404, ""),
    })
    .await;
    let base = format!("{}/custom/", up.base);
    let mut a = login("xai", "probe-api.json", &base);
    a.metadata.insert("models".into(), json!([{"name":"grok-3-mini"}]));
    let a = Arc::new(a);
    let b = Arc::new(login("xai", "probe-chat.json", &base));
    let cfg = Arc::new(
        Config::parse(
            "oauth:\n  model-alias:\n    xai: [{name: grok-4.3, alias: small}]\n  excluded-models: {xai: [grok-4.6]}",
        )
        .unwrap(),
    );
    let probes = Arc::new(Probes::new(CACHE_TTL));
    let creds = [a.clone(), b.clone()];
    let clients = executors();
    probes.registered(&clients, &creds, &cfg);
    let registry = || Registry::build(&cfg, &creds);
    until(|| {
        !registry().client_supports(&a.id, "grok-4.7-build-fast") && !registry().client_supports(&b.id, "grok-4.3")
    })
    .await;
    let r = registry();
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    for id in ["small", "grok-3-mini", "grok-imagine-image"] {
        assert!(r.client_supports(&a.id, id));
        assert!(!r.client_supports(&b.id, id));
    }
    for id in ["grok-4.6", "grok-4.3"] {
        assert!(r.providers(id).is_empty());
    }
    assert!(
        account_model_listing(&cfg, &global_aliases(&cfg), &a, 0, &Default::default())
            .any(|(m, excluded)| m.id == "grok-4.6" && excluded)
    );
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn failed_refreshes_keep_the_last_answer_until_the_token_is_renewed() {
    for (provider, good, empty, next, before, after) in [
        (
            "codex",
            CODEX,
            r#"{"models":[]}"#,
            r#"{"models":[{"slug":"gpt-5.6-terra","visibility":"list"}]}"#,
            "gpt-6.3-astra",
            "gpt-5.6-terra",
        ),
        ("xai", API, r#"{"data":[]}"#, CHAT, "grok-4.3", "grok-4.7-build-fast"),
    ] {
        let count = AtomicUsize::default();
        let up = upstream(move |auth| match count.fetch_add(1, Ordering::SeqCst) {
            0 => Reply::Answer(200, good),
            1 => Reply::Answer(200, empty),
            2 => Reply::Answer(200, "not json"),
            3 => Reply::Answer(500, ""),
            _ if auth == "Bearer renewed" => Reply::Answer(200, next),
            _ => Reply::Answer(401, ""),
        })
        .await;
        let (capabilities, now) = clock();
        let probes = Arc::new(Probes {
            capabilities,
            ..Probes::new(CACHE_TTL)
        });
        let cfg = Arc::new(Config::default());
        let clients = executors();
        let mut c = login(provider, &format!("probe-renew-{provider}.json"), &up.base);
        let key = ProbeKey::new(&c, "", 0);
        let listed = |c: &Credential| Registry::build(&cfg, &[Arc::new(c.clone())]);
        for elapsed in [0, 300, 60, 60, 60] {
            advance(&now, elapsed);
            c.revision += 1;
            probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
            until(|| {
                probes.capabilities.cached(&key, probes.capabilities.now()).is_some()
                    || !lock(&probes.capabilities.failures).is_empty()
            })
            .await;
            until(|| !listed(&c).client_supports(&c.id, after)).await;
            let registry = listed(&c);
            assert!(registry.client_supports(&c.id, before));
            if provider == "xai" {
                assert_eq!(registry.discovered_alias("grok-4.6-latest"), Some("grok-4.6"));
            }
        }
        c.revision += 1;
        c.metadata.insert("access_token".into(), json!("renewed"));
        probes.registered(&clients, &[Arc::new(c.clone())], &cfg);
        until(|| listed(&c).client_supports(&c.id, after)).await;
        assert!(!listed(&c).client_supports(&c.id, before));
        assert_eq!(listed(&c).discovered_alias("grok-4.6-latest"), None);
        assert_eq!(up.hits.load(Ordering::SeqCst), 6);
        probes.registered(&clients, &[], &cfg);
    }
}

#[tokio::test]
async fn api_keys_keep_configured_models_and_never_probe() {
    let cfg = Arc::new(
        Config::parse(
            r#"
api-keys:
  codex:
    - base-url: 'http://127.0.0.1:1/v1'
      keys: [{api-key: fixture-c}]
      models: [{name: configured-c}]
  xai:
    - base-url: 'http://127.0.0.1:1/v1'
      keys: [{api-key: fixture-x}]
      models: [{name: configured-x}]
"#,
        )
        .unwrap(),
    );
    let creds: Vec<_> = crate::credentials::from_config(&cfg)
        .into_iter()
        .map(Arc::new)
        .collect();
    let probes = Arc::new(Probes::new(CACHE_TTL));
    probes.registered(&executors(), &creds, &cfg);
    assert!(lock(&probes.seen).is_empty());
    let registry = Registry::build(&cfg, &creds);
    assert_eq!(registry.providers("configured-c"), ["codex"]);
    assert_eq!(registry.providers("configured-x"), ["xai"]);
}

#[tokio::test]
async fn both_probes_use_the_login_proxy_and_only_its_configured_address() {
    let clients = executors();
    let cfg = Arc::new(Config::default());
    for (provider, answer, removed) in [("codex", CODEX, "gpt-5.6-sol"), ("xai", API, "grok-3-mini")] {
        let proxy = upstream(move |_| Reply::Answer(200, answer)).await;
        let mut c = login(
            provider,
            &format!("probe-proxy-{provider}.json"),
            "http://127.0.0.1:1/relay",
        );
        c.attributes.insert("proxy_url".into(), proxy.base.clone());
        let creds = [Arc::new(c)];
        let probes = Arc::new(Probes::new(CACHE_TTL));
        probes.registered(&clients, &creds, &cfg);
        until(|| Registry::build(&cfg, &creds).providers(removed).is_empty()).await;
        assert!(lock(&proxy.last).starts_with("GET http://127.0.0.1:1/relay/models"));
        assert_eq!(proxy.hits.load(Ordering::SeqCst), 1);
        probes.registered(&clients, &[], &cfg);
    }
}
