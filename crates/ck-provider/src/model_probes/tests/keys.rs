//! Loopback directories for API keys.

use super::*;
use crate::candidate::{admission, route_match};
use crate::kimi_fixture::LogCapture;
use crate::registry::dynamic::{Registry, global_aliases};

fn config(yaml: &str) -> (Arc<Config>, Vec<Arc<Credential>>) {
    let cfg = Arc::new(Config::parse(yaml).unwrap());
    let creds = crate::credentials::from_config(&cfg)
        .into_iter()
        .map(Arc::new)
        .collect();
    (cfg, creds)
}

fn probes(up: &Upstream) -> Arc<Probes> {
    Arc::new(Probes {
        capabilities: Capabilities {
            key_origin: Some(up.base.clone()),
            ..Capabilities::default()
        },
        ..Probes::new(CACHE_TTL)
    })
}

async fn finished(probes: &Probes, creds: &[Arc<Credential>]) {
    until(|| {
        creds
            .iter()
            .all(|c| lock(&probes.seen).get(&c.id).is_some_and(|r| r.due.is_some()))
    })
    .await;
}

#[tokio::test]
async fn claude_pages_qualify_each_key_and_keep_dated_and_undated_names() {
    let up = routed(|key, path| match (key, path) {
        ("mock-key-one", "/v1/models?limit=1000") => Reply::Answer(
            200,
            r#"{"data":[null,{"id":"claude/invalid"},{"id":"claude-haiku-4-5"},{"id":"claude-sonnet-4-6-20260217"}],"has_more":true,"last_id":"claude-sonnet-4-6-20260217"}"#,
        ),
        ("mock-key-one", "/v1/models?limit=1000&after_id=claude-sonnet-4-6-20260217") => Reply::Answer(
            200,
            r#"{"data":[{"id":"claude-opus-9","display_name":"New Opus","max_input_tokens":300000,"max_tokens":16000,"capabilities":{"effort":{"supported":true,"low":{"supported":true},"medium":{"supported":false},"high":{"supported":true}},"thinking":{"supported":true,"types":{"enabled":{"supported":true},"adaptive":{"supported":true},"disabled":{"supported":true}}}}},{"id":"claude-preview-20260101"},{"id":"claude-test"},{"id":"claude-sonnet-4-5-20250929"}],"has_more":false}"#,
        ),
        ("mock-key-two", "/v1/models?limit=1000") => Reply::Answer(
            200,
            include_str!("fixtures/claude-list.json"),
        ),
        _ => Reply::Answer(400, ""),
    })
    .await;
    let (cfg, creds) = config(
        "api-keys:\n  claude:\n  - excluded-models: [claude-sonnet-4-5*]\n    keys: [{api-key: mock-key-one}, {api-key: mock-key-two}]\n",
    );
    let (first, second) = (&creds[0], &creds[1]);
    let clients = executors();
    let probes = probes(&up);
    let retired = "claude-3-5-haiku-20241022";
    assert!(Registry::build(&cfg, &creds).client_supports(&first.id, retired));
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 3);
    let head = lock(&up.last).to_ascii_lowercase();
    assert!(head.contains("anthropic-version: 2023-06-01\r\n"));
    assert!(!head.lines().next().unwrap().contains("mock-key-"));
    let registry = Registry::build(&cfg, &creds);
    assert!(!registry.ids().any(|id| id == retired));
    for key in &creds {
        for id in ["claude-haiku-4-5", "claude-haiku-4-5-20251001"] {
            assert!(registry.client_supports(&key.id, id), "{id}");
        }
    }
    assert!(registry.client_supports(&first.id, "claude-sonnet-4-6"));
    assert!(registry.client_supports(&first.id, "claude-sonnet-4-6-20260217"));
    for id in [
        "claude-test",
        "claude-preview-20260101",
        "claude-sonnet-4-5-20250929",
        "claude-sonnet-4-5",
    ] {
        assert!(registry.providers(id).is_empty(), "{id}");
    }
    let model = "claude-opus-9";
    let spec = registry.client_model(&first.id, model).unwrap();
    assert_eq!(spec.display_name, "New Opus");
    assert_eq!(spec.context_length, 300000);
    assert_eq!(spec.max_completion_tokens, 16000);
    let thinking = spec.thinking.as_ref().unwrap();
    assert_eq!(thinking.levels, ["low", "high"]);
    assert_eq!(thinking.min, 1024);
    assert!(thinking.dynamic_allowed && thinking.zero_allowed);
    let (route, _) = route_match(&registry, &creds, model, &[]);
    let aliases = global_aliases(&cfg);
    assert!(admission(&registry, &aliases, &route.providers, first, model).is_some());
    assert!(admission(&registry, &aliases, &route.providers, second, model).is_none());
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn openai_list_keeps_supported_main_ids() {
    let up = routed(|key, path| {
        assert_eq!(key, "Bearer mock-openai");
        assert_eq!(path, "/v1/models");
        Reply::Answer(200, r#"{"object":"list","data":[null,{"id":"gpt-invalid/segment"},{"id":"gpt-malformed","created":"today"},{"id":"gpt-6-sol","object":"model","owned_by":"openai"},{"id":"gpt-9-mini","created":123,"owned_by":"openai"},{"id":"gpt-9-mini-2026-01-01"},{"id":"gpt-9-preview-2026-01-01"},{"id":"gpt-9-test"},{"id":"gpt-4o-realtime-preview"},{"id":"text-embedding-3-small"}]}"#)
    }).await;
    let (cfg, creds) = config(
        "api-keys:\n  codex:\n  - base-url: https://api.openai.com/v1\n    keys: [{api-key: mock-openai}]\n  openai-compatibility:\n  - name: official\n    base-url: https://api.openai.com/v1\n    keys: [{api-key: mock-openai}]\n",
    );
    let clients = executors();
    let probes = probes(&up);
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    let registry = Registry::build(&cfg, &creds);
    assert_eq!(registry.ids().collect::<Vec<_>>(), ["gpt-6-sol", "gpt-9-mini"]);
    for key in &creds {
        assert_eq!(
            registry
                .execution_model(key, "gpt-9-mini", "gpt-9-mini")
                .unwrap()
                .created,
            123
        );
    }
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn gemini_pages_use_only_models_with_served_methods() {
    let up = routed(|key, path| {
        assert_eq!(key, "mock-gemini");
        Reply::Answer(200, match path {
            "/v1beta/models?pageSize=1000" => r#"{"models":[null,{"name":"models/gemini/bad","supportedGenerationMethods":["generateContent"]}],"nextPageToken":"cursor+=&next=yes"}"#,
            "/v1beta/models?pageSize=1000&pageToken=cursor%2B%3D%26next%3Dyes" => r#"{"models":[{"name":"models/gemini-9-pro","displayName":"New Gemini","inputTokenLimit":123000,"outputTokenLimit":8000,"supportedGenerationMethods":["streamGenerateContent"]},{"name":"models/gemini-counter","supportedGenerationMethods":["countTokens"]},{"name":"models/gemini-9-audio","supportedGenerationMethods":["generateContent"]}],"nextPageToken":"captured"}"#,
            "/v1beta/models?pageSize=1000&pageToken=captured" => include_str!("fixtures/gemini-list.json"),
            _ => panic!("unexpected path: {path}"),
        })
    }).await;
    let (cfg, creds) = config("api-keys:\n  gemini:\n  - keys: [{api-key: mock-gemini}]\n");
    let clients = executors();
    let probes = probes(&up);
    let retired = "gemini-3-pro-preview";
    assert!(Registry::build(&cfg, &creds).client_supports(&creds[0].id, retired));
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 3);
    let head = lock(&up.last).to_ascii_lowercase();
    assert!(head.contains("x-goog-api-key: mock-gemini\r\n"));
    let registry = Registry::build(&cfg, &creds);
    assert_eq!(
        registry.ids().collect::<Vec<_>>(),
        [
            "gemini-2.5-flash",
            "gemini-9-pro",
            "gemma-4-31b-it",
            "gemini-2.5-flash-image"
        ]
    );
    let flash = registry.client_model(&creds[0].id, "gemini-2.5-flash").unwrap();
    assert!(
        flash
            .supported_generation_methods
            .iter()
            .any(|m| m == "createCachedContent")
    );
    let spec = registry.client_model(&creds[0].id, "gemini-9-pro").unwrap();
    assert_eq!(spec.input_token_limit, 123000);
    assert_eq!(spec.output_token_limit, 8000);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn failed_key_lists_leave_builtins() {
    for (status, body) in [
        (401, ""),
        (500, ""),
        (200, r#"{"data":[],"has_more":false}"#),
        (200, r#"{"data":[null,{"id":"claude/invalid"}],"has_more":false}"#),
        (200, r#"{"data":{},"has_more":false}"#),
    ] {
        let up = upstream(move |_| Reply::Answer(status, body)).await;
        let (cfg, creds) = config("api-keys:\n  claude:\n  - keys: [{api-key: fallback-key}]\n");
        let clients = executors();
        let probes = probes(&up);
        let before = Registry::build(&cfg, &creds);
        probes.registered(&clients, &creds, &cfg);
        finished(&probes, &creds).await;
        assert_eq!(up.hits.load(Ordering::SeqCst), 1);
        let after = Registry::build(&cfg, &creds);
        assert!(!before.ids().collect::<Vec<_>>().is_empty());
        assert_eq!(before.ids().collect::<Vec<_>>(), after.ids().collect::<Vec<_>>());
        probes.registered(&clients, &[], &cfg);
    }
}

#[tokio::test]
async fn key_probes_skip_relays_and_groups_with_models() {
    let up = upstream(|_| Reply::Answer(500, "")).await;
    let (cfg, creds) = config(&format!(
        "api-keys:\n  claude:\n  - base-url: {}\n    keys: [{{api-key: mock-relay}}]\n  - models: [{{name: only-this}}]\n    keys: [{{api-key: mock-configured}}]\n  codex:\n  - base-url: https://api.openai.com.example.test/v1\n    keys: [{{api-key: mock-other-host}}]\n",
        up.base,
    ));
    assert_eq!(creds.len(), 3);
    let probes = probes(&up);
    probes.registered(&executors(), &creds, &cfg);
    assert!(lock(&probes.seen).is_empty());
    assert_eq!(up.hits.load(Ordering::SeqCst), 0);
    let registry = Registry::build(&cfg, &creds);
    assert!(registry.client_supports(&creds[0].id, "claude-3-5-haiku-20241022"));
    assert_eq!(registry.client_models(&creds[1].id).collect::<Vec<_>>(), ["only-this"]);
}

#[tokio::test]
async fn key_probe_keeps_last_good_list_when_a_later_page_fails() {
    let revision = Arc::new(AtomicUsize::default());
    let state = revision.clone();
    let up = routed(move |_, path| match (state.load(Ordering::SeqCst), path) {
        (0, "/v1/models?limit=1000") => Reply::Answer(200, r#"{"data":[{"id":"claude-sonnet-4-6"}],"has_more":false}"#),
        (1, "/v1/models?limit=1000") => Reply::Answer(
            200,
            r#"{"data":[{"id":"claude-opus-9"}],"has_more":true,"last_id":"claude-opus-9"}"#,
        ),
        (1, "/v1/models?limit=1000&after_id=claude-opus-9") => Reply::Answer(500, ""),
        _ => panic!("unexpected path: {path}"),
    })
    .await;
    let (cfg, creds) = config("api-keys:\n  claude:\n  - keys: [{api-key: refresh-key}]\n");
    let clients = executors();
    let (capabilities, now) = clock();
    let probes = Arc::new(Probes {
        capabilities: Capabilities {
            key_origin: Some(up.base.clone()),
            ..capabilities
        },
        ..Probes::new(CACHE_TTL)
    });
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    let listed = || {
        Registry::build(&cfg, &creds)
            .ids()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(), ["claude-sonnet-4-6"]);
    revision.store(1, Ordering::SeqCst);
    advance(&now, CACHE_TTL.as_secs());
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 3);
    assert_eq!(listed(), ["claude-sonnet-4-6"]);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn key_probe_does_not_follow_redirects() {
    let other = upstream(|_| Reply::Answer(200, "")).await;
    let target: &'static str = format!("{}/models", other.base).leak();
    let up = upstream(move |_| Reply::Redirect(302, target)).await;
    let (cfg, creds) = config("api-keys:\n  gemini:\n  - keys: [{api-key: redirect-key}]\n");
    let clients = executors();
    let probes = probes(&up);
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    assert_eq!(other.hits.load(Ordering::SeqCst), 0);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn a_readable_list_with_no_served_models_removes_builtins() {
    let up = upstream(|_| {
        Reply::Answer(
            200,
            r#"{"models":[{"name":"models/gemini-2.5-flash","supportedGenerationMethods":["countTokens"]}]}"#,
        )
    })
    .await;
    let (cfg, creds) = config("api-keys:\n  gemini:\n  - keys: [{api-key: count-only-key}]\n");
    let clients = executors();
    let probes = probes(&up);
    assert!(Registry::build(&cfg, &creds).client_supports(&creds[0].id, "gemini-2.5-flash"));
    probes.registered(&clients, &creds, &cfg);
    finished(&probes, &creds).await;
    assert_eq!(Registry::build(&cfg, &creds).ids().count(), 0);
    probes.registered(&clients, &[], &cfg);
}

#[tokio::test]
async fn failures_warn_per_credential_until_a_success() {
    let phase = Arc::new(AtomicUsize::default());
    let state = phase.clone();
    let up = upstream(move |header| match (state.load(Ordering::SeqCst), header) {
        (2, "Bearer mock-sign-in") => Reply::Answer(200, LITE_ANSWER),
        (2, _) => Reply::Answer(200, include_str!("fixtures/claude-list.json")),
        (_, "Bearer mock-sign-in") => Reply::Answer(403, "private-list-answer"),
        _ => Reply::Answer(503, "private-list-answer"),
    })
    .await;
    let (cfg, mut creds) = config("api-keys:\n  claude:\n  - keys: [{api-key: mock-probe-warning}]\n");
    creds.push(Arc::new(credential(
        "warning-sign-in.json",
        "mock-sign-in",
        &[("base_url", &up.base)],
    )));
    let clients = executors();
    let (mut capabilities, now) = clock();
    capabilities.key_origin = Some(up.base.clone());
    let probes = Arc::new(Probes {
        capabilities,
        ..Probes::new(CACHE_TTL)
    });
    let capture = LogCapture::default();
    let _logs = capture.install();
    for (step, count) in [2, 2, 2, 4].into_iter().enumerate() {
        phase.store(step, Ordering::SeqCst);
        advance(&now, CACHE_TTL.as_secs());
        for c in &mut creds {
            Arc::make_mut(c).revision += 1;
        }
        probes.registered(&clients, &creds, &cfg);
        finished(&probes, &creds).await;
        assert_eq!(up.hits.load(Ordering::SeqCst), (step + 1) * 2);
        let logs = lock(&capture.0);
        let warnings: Vec<_> = logs.iter().filter(|s| s.contains("model probe failed")).collect();
        assert_eq!(warnings.len(), count, "{warnings:?}");
        for (c, status) in creds.iter().zip([503, 403]) {
            let matching = warnings
                .iter()
                .filter(|s| {
                    s.contains(&format!("provider={} ", c.provider))
                        && s.contains(&format!("credential={} ", c.id))
                        && s.contains(&format!("error=Http({status}) "))
                        && !s.contains("private-list-answer")
                        && !s.contains("mock-probe-warning")
                        && !s.contains("mock-sign-in")
                })
                .count();
            assert_eq!(matching, count / 2, "{warnings:?}");
        }
    }
    probes.registered(&clients, &[], &cfg);
}
