//! Relay discovery, routing and account listings.

use super::*;

#[tokio::test]
async fn relay_key_lists() {
    const DATA: &str = r#"{"data":[{"id":"vendor/chat-one"},{"id":"relay-excluded"},{"id":"relay-image"},{"id":"relay-voice"},{"id":"relay-embedding"}]}"#;
    const GEMINI: &str = r#"{"models":[{"name":"models/vendor/chat-one"},{"name":"models/relay-excluded"},{"name":"models/relay-image"},{"name":"models/relay-voice"},{"name":"models/relay-embedding"},{"name":"models/vector-only","supportedGenerationMethods":["embedContent"]}]}"#;
    for (family, path, builtin, body, later) in [
        (
            "claude",
            "/relay/v1/models",
            "claude-sonnet-4-6",
            DATA,
            r#"{"data":[{"id":"claude-sonnet-4-6","max_input_tokens":1}]}"#,
        ),
        (
            "codex",
            "/relay/models",
            "gpt-6-sol",
            DATA,
            r#"{"data":[{"id":"gpt-6-sol"}]}"#,
        ),
        (
            "gemini",
            "/relay/v1beta/models",
            "gemini-2.5-flash",
            GEMINI,
            r#"{"models":[{"name":"models/gemini-2.5-flash","inputTokenLimit":1}]}"#,
        ),
        (
            "meta",
            "/relay/models",
            "muse-spark-1.3",
            DATA,
            r#"{"data":[{"id":"muse-spark-1.3"}]}"#,
        ),
    ] {
        check_relay_list(family, path, builtin, body, later).await;
    }
}

async fn check_relay_list(family: &str, path: &'static str, builtin: &str, body: &'static str, later: &'static str) {
    let phase = Arc::new(AtomicUsize::default());
    let state = phase.clone();
    let up = routed(move |_, target| {
        assert_eq!(target, path);
        match state.load(Ordering::SeqCst) {
            0 | 2 => Reply::Answer(404, "not a list"),
            1 => Reply::Answer(200, body),
            3 => Reply::Answer(200, r#"{"error":"not a list"}"#),
            4 => Reply::Answer(200, later),
            _ if path.contains("v1beta") => Reply::Answer(200, r#"{"models":[]}"#),
            _ => Reply::Answer(200, r#"{"data":[]}"#),
        }
    })
    .await;
    let (cfg, creds) = config(&format!(
        "api-keys:\n  {family}:\n  - base-url: {base}/relay/\n    prefix: via\n    excluded-models: [relay-excluded]\n    keys: [{{api-key: mock-relay-list}}]\n  - base-url: {base}/relay/\n    models: [{{name: only-this, alias: configured}}]\n    keys: [{{api-key: mock-configured-list}}]\n",
        base = up.base,
    ));
    let [relay, configured] = creds.as_slice() else {
        panic!("expected two keys")
    };
    let clients = executors();
    let (capabilities, now) = clock();
    let probes = Arc::new(Probes {
        capabilities,
        ..Probes::new(CACHE_TTL)
    });
    let aliases = global_aliases(&cfg);
    let capture = LogCapture::default();
    let _logs = capture.install();
    for (step, expected) in [
        // Without a list the built-in models stay.
        None,
        Some(&["vendor/chat-one", "via/vendor/chat-one"][..]),
        Some(&["vendor/chat-one", "via/vendor/chat-one"]),
        Some(&["vendor/chat-one", "via/vendor/chat-one"]),
        Some(&[builtin, &format!("via/{builtin}")]),
        Some(&[]),
    ]
    .into_iter()
    .enumerate()
    {
        phase.store(step, Ordering::SeqCst);
        probes.registered(&clients, &creds, &cfg);
        finished(&probes, &creds[..1]).await;
        assert_eq!(lock(&probes.seen).len(), 1, "{family}");
        assert_eq!(up.hits.load(Ordering::SeqCst), step + 1, "{family}");
        let registry = Registry::build(&cfg, &creds);
        if let Some(expected) = expected {
            assert_relay_models(&cfg, &creds, relay, builtin, expected);
        } else {
            assert!(registry.client_supports(&relay.id, builtin), "{family}");
        }
        assert_eq!(
            registry.client_models(&configured.id).collect::<Vec<_>>(),
            ["configured"]
        );
        assert_eq!(
            crate::registry::dynamic::execution_models(&aliases, configured, "configured").0,
            ["only-this"]
        );
        assert_relay_headers(family, &lock(&up.last));
        advance(&now, CACHE_TTL.as_secs());
    }
    let warnings = lock(&capture.0)
        .iter()
        .filter(|s| s.contains("name the models in the group"))
        .count();
    assert_eq!(warnings, 2, "{family}");
    probes.registered(&clients, &[], &cfg);
}

fn assert_relay_models(cfg: &Config, creds: &[Arc<Credential>], relay: &Credential, builtin: &str, expected: &[&str]) {
    use crate::registry::dynamic::{account_model_listing, models_for};
    let registry = Registry::build(cfg, creds);
    let aliases = global_aliases(cfg);
    assert_eq!(
        registry.client_models(&relay.id).collect::<HashSet<_>>(),
        expected.iter().copied().collect::<HashSet<_>>(),
        "{}",
        relay.provider
    );
    let account: Vec<_> = models_for(cfg, &aliases, relay, 0).into_iter().map(|m| m.id).collect();
    assert_eq!(account, expected);
    let dashboard: Vec<_> = account_model_listing(cfg, &aliases, relay, 0, &Default::default())
        .filter_map(|(m, excluded)| (!excluded).then_some(m.id))
        .collect();
    assert_eq!(dashboard, expected);
    for id in expected.iter().copied().chain([builtin]) {
        let (route, _) = route_match(&registry, creds, id, &[]);
        assert_eq!(
            admission(&registry, &aliases, &route.providers, relay, id).is_some(),
            expected.contains(&id),
            "{id}"
        );
    }
    if expected.contains(&"vendor/chat-one") {
        let spec = registry.client_model(&relay.id, "vendor/chat-one").unwrap();
        assert!(spec.thinking.is_none());
        assert_eq!(
            (spec.context_length, spec.input_token_limit, spec.max_completion_tokens),
            (0, 0, 0)
        );
    }
    if expected.contains(&builtin) {
        let spec = registry.client_model(&relay.id, builtin).unwrap();
        let known = crate::registry::pinned().lookup(builtin).unwrap();
        assert_eq!(spec.thinking, known.thinking);
        assert_ne!(spec.context_length, 1);
        assert_ne!(spec.input_token_limit, 1);
    }
}

fn assert_relay_headers(family: &str, head: &str) {
    let head = head.to_ascii_lowercase();
    if family == "gemini" {
        assert!(head.contains("x-goog-api-key: mock-relay-list\r\n"));
    } else {
        assert!(head.contains("authorization: bearer mock-relay-list\r\n"));
        assert!(!head.contains("x-api-key:"));
    }
    if family == "claude" {
        assert!(head.contains("anthropic-version: 2023-06-01\r\n"));
    }
}

#[tokio::test]
async fn model_list_without_an_api_key() {
    let up = routed(|key, path| {
        assert_eq!(path, "/v1/models");
        assert!(key.is_empty());
        Reply::Answer(200, r#"{"data":[{"id":"local-model"}]}"#)
    })
    .await;
    let (cfg, creds) = config(&format!(
        "api-keys:\n  claude:\n  - base-url: {}\n    keys: [{{}}]\n",
        up.base
    ));
    let [relay] = creds.as_slice() else {
        panic!("expected one relay")
    };
    let probes = Arc::new(Probes::new(CACHE_TTL));
    probes.registered(&executors(), &creds, &cfg);
    finished(&probes, &creds).await;
    assert_relay_models(&cfg, &creds, relay, "claude-sonnet-4-6", &["local-model"]);
    probes.registered(&executors(), &[], &cfg);
}

#[tokio::test]
async fn a_codex_relay_keeps_the_image_models_it_lists() {
    let up = routed(|_, path| {
        assert_eq!(path, "/v1/models");
        Reply::Answer(200, r#"{"data":[{"id":"gpt-image-2"},{"id":"other-image"}]}"#)
    })
    .await;
    let (cfg, creds) = config(&format!(
        "api-keys:\n  codex:\n  - base-url: {}/v1\n    keys: [{{api-key: mock-relay-list}}]\n",
        up.base
    ));
    let probes = Arc::new(Probes::new(CACHE_TTL));
    probes.registered(&executors(), &creds, &cfg);
    finished(&probes, &creds).await;
    let registry = Registry::build(&cfg, &creds);
    assert_eq!(
        registry.client_models(&creds[0].id).collect::<Vec<_>>(),
        ["gpt-image-2"]
    );
    let picture = registry.client_model(&creds[0].id, "gpt-image-2").unwrap();
    assert_eq!(picture.supported_output_modalities, ["image"]);
    probes.registered(&executors(), &[], &cfg);
}
