//! Codex Alpha Search through the real router, against a loopback upstream. Fake tokens only.

use std::future::IntoFuture as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::OriginalUri;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;

use crate::Runtime;

type Seen = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;
/// The upstream's answers, in the order calls arrive.
type Script = Arc<Mutex<Vec<(u16, &'static str)>>>;

/// The search result the client gets back as the upstream sent it, native members included.
const RESULT: &str =
    r#"{"output":"Rust","encrypted_output":"b3BhcXVl","results":[{"ref_id":"turn0search0","rank":1}],"next":null}"#;
const SEARCH: &str = r#"{"id":"s-1","model":"gpt-5.5","commands":{"search_query":[{"q":"rust <ws>"}]},"prompt_cache_key":"k","prompt_cache_retention":"24h"}"#;
const WEB_REFUSAL: &str =
    "<html>\n  <head><meta name=\"viewport\"><style global>body{font-family:Arial}</style></head></html>";

struct Case {
    name: &'static str,
    /// Credentials besides the API key without `alpha-search`, which is never a candidate.
    oauth: &'static [&'static str],
    script: &'static [(u16, &'static str)],
    body: &'static str,
    status: u16,
    /// The client's body as JSON, or a substring of an error body.
    expected: &'static str,
    /// The access tokens the upstream saw, in either order.
    tokens: &'static [&'static str],
}

fn case(name: &'static str, body: &'static str, status: u16, expected: &'static str) -> Case {
    Case {
        name,
        oauth: &["b"],
        script: &[],
        body,
        status,
        expected,
        tokens: &[],
    }
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            script: &[(200, RESULT)],
            tokens: &["at-b"],
            ..case(
                "a result reaches the client as the upstream sent it",
                SEARCH,
                200,
                RESULT,
            )
        },
        Case {
            oauth: &["b", "c"],
            script: &[(500, r#"{"error":{"message":"down"}}"#), (200, RESULT)],
            tokens: &["at-b", "at-c"],
            ..case(
                "an upstream refusal fails over to the next credential",
                SEARCH,
                200,
                RESULT,
            )
        },
        Case {
            oauth: &["b", "c"],
            script: &[(403, WEB_REFUSAL), (200, RESULT)],
            tokens: &["at-b", "at-c"],
            ..case("a web refusal fails over to the next credential", SEARCH, 200, RESULT)
        },
        // Go selects with the route model: no credential registers this one.
        case(
            "an unknown model finds no credential",
            r#"{"id":"s-1","model":"gpt-nope","commands":{}}"#,
            503,
            "auth_not_found: no auth available",
        ),
        Case {
            oauth: &[],
            ..case(
                "only credentials the policy admits are candidates",
                SEARCH,
                503,
                "auth_not_found: no auth available",
            )
        },
        case(
            "a body that is not a search request is the client's error",
            r#"["gpt-5.5"]"#,
            400,
            "Invalid request",
        ),
        case(
            "a duplicate member is the client's error",
            r#"{"id":"s-1","id":"s-1","model":"gpt-5.5"}"#,
            400,
            "duplicate JSON key",
        ),
        case(
            "invalid JSON is the client's error",
            r#"{"query":"q""#,
            400,
            "Invalid request",
        ),
    ]
}

async fn serve(app: axum::Router) -> (String, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (url, tokio::spawn(axum::serve(listener, app).into_future()))
}

fn upstream(seen: Seen, script: Script) -> axum::Router {
    axum::Router::new().fallback(move |OriginalUri(uri): OriginalUri, headers: HeaderMap, body: Bytes| {
        let (seen, script) = (seen.clone(), script.clone());
        async move {
            seen.lock().unwrap().push((uri.path().to_owned(), headers, body));
            let (status, body) = script.lock().unwrap().remove(0);
            let status = StatusCode::from_u16(status).unwrap();
            let content_type = if body.starts_with("<html>") {
                "text/html"
            } else {
                "application/json"
            };
            (status, [("content-type", content_type)], body).into_response()
        }
    })
}

/// A runtime with one API key without `alpha-search`, which round-robin would pick first,
/// and the `oauth` logins, whose searches go to `upstream_url`.
async fn runtime(directory: &PathBuf, upstream_url: &str, oauth: &[&str]) -> Arc<Runtime> {
    std::fs::create_dir_all(directory).unwrap();
    let store = Arc::new(crate::testing::config_store(&directory.join("cooker.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(store).unwrap();
    let mut config = ck_config::Config::parse(&format!(
        "access: {{api-keys: [test-key]}}\n\
         observability: {{usage: {{usage-statistics-enabled: true}}}}\n\
         api-keys:\n  codex:\n    - name: plain\n      base-url: {upstream_url}\n      \
         keys: [{{api-key: sk-FAKE}}]\n      models: [{{name: gpt-5.5}}]\n"
    ))
    .unwrap();
    config.auth_dir = db.auth_dir();
    let mut credentials = ck_provider::credentials::from_config(&config);
    for id in oauth {
        let meta = serde_json::json!({"type":"codex","access_token":format!("at-{id}"),"account_id":"acct-FAKE"});
        let file = config.auth_dir.join(format!("{id}-oauth.json"));
        let mut credential =
            ck_provider::credentials::from_document(&config.auth_dir, &file, meta.as_object().unwrap().clone())
                .unwrap()
                .unwrap();
        credential.attributes.insert("auth_kind".into(), "oauth".into());
        credentials.push(credential);
    }
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    let control = crate::testing::control(Arc::new(config)).await;
    let mut rt = Runtime::new(control, streams, credentials, db).unwrap();
    let client = wreq::Client::new();
    Arc::get_mut(&mut rt).unwrap().executors.codex =
        CodexExecutor::with_client(client.clone(), CodexOAuth::new(client))
            .with_alpha_base_url(format!("{upstream_url}/backend-api/codex"));
    rt
}

fn assert_sent(name: &str, seen: &[(String, HeaderMap, Bytes)]) {
    for (path, headers, body) in seen {
        assert_eq!(path, "/backend-api/codex/alpha/search", "{name}");
        assert_eq!(
            String::from_utf8_lossy(body),
            r#"{"commands":{"search_query":[{"q":"rust \u003cws\u003e"}]},"id":"s-1","model":"gpt-5.5"}"#,
            "{name}: prompt cache fields stripped with Go's map re-marshal"
        );
        assert_eq!(headers["chatgpt-account-id"], "acct-FAKE", "{name}");
        assert_eq!(headers["originator"], "codex_cli_rs", "{name}");
        assert_eq!(headers["user-agent"], "codex_cli_rs/0.150.0", "{name}");
        assert_eq!(headers["version"], "0.150.0", "{name}");
        assert_eq!(headers["session_id"], "s-1", "{name}");
    }
}

async fn check(case: Case) {
    let name = case.name;
    let seen: Seen = Arc::default();
    let script: Script = Arc::new(Mutex::new(case.script.to_vec()));
    let (upstream_url, upstream_server) = serve(upstream(seen.clone(), script)).await;
    let directory = std::env::temp_dir().join(format!("ck-alpha-{}", uuid::Uuid::new_v4().simple()));
    let rt = runtime(&directory, &upstream_url, case.oauth).await;
    rt.usage_queue().configure(true, rt.control.view().config());
    let (proxy, server) = serve(crate::router(rt.clone())).await;
    let response = wreq::Client::new()
        .post(format!("{proxy}/backend-api/codex/alpha/search"))
        .header("user-agent", "codex_cli_rs/0.150.0")
        .header("version", "0.150.0")
        .header("session_id", "s-1")
        .header("authorization", "Bearer test-key")
        .header("x-ck-stream-cursor", "v1.b.0")
        .body(case.body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let content_type = response.headers()["content-type"].clone();
    let stream = response.headers().get("x-ck-stream-id").cloned();
    let text = response.text().await.unwrap();
    assert_eq!(status, case.status, "{name}: {text}");
    assert_eq!(content_type, "application/json", "{name}");
    if case.status == 200 {
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(json(&text), json(case.expected), "{name}");
        // A resume from the start repeats the body the client got.
        let resumed = wreq::Client::new()
            .get(format!("{proxy}/v1/streams?after=v1.b.0"))
            .header("authorization", "Bearer test-key")
            .header("x-ck-stream-id", stream.expect("a committed stream"))
            .send()
            .await
            .unwrap();
        assert_eq!(resumed.status().as_u16(), 200, "{name}");
        assert_eq!(resumed.text().await.unwrap(), text, "{name}");
    } else {
        assert!(text.contains(case.expected), "{name}: {text}");
    }
    // Go's Alpha Search reports no usage; an attempt settles on its own task.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        rt.usage_queue().pop_oldest(usize::MAX).is_empty(),
        "{name}: usage record"
    );
    let seen = seen.lock().unwrap();
    let mut tokens: Vec<_> = seen
        .iter()
        .map(|(_, headers, _)| headers["authorization"].to_str().unwrap().trim_start_matches("Bearer "))
        .collect();
    // Which login is picked first depends on where its file is; each is tried once.
    tokens.sort_unstable();
    assert_eq!(tokens, case.tokens, "{name}: client key never forwarded");
    assert_sent(name, &seen);
    server.abort();
    upstream_server.abort();
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn alpha_search_serves_eligible_credentials_and_fails_over_before_answering() {
    for case in cases() {
        check(case).await;
    }
}

#[tokio::test]
async fn alpha_search_web_refusal_does_not_cool_the_account() {
    let seen: Seen = Arc::default();
    let script = Arc::new(Mutex::new(vec![(403, WEB_REFUSAL), (200, RESULT)]));
    let (upstream_url, upstream_server) = serve(upstream(seen.clone(), script)).await;
    let directory = std::env::temp_dir().join(format!("ck-alpha-{}", uuid::Uuid::new_v4().simple()));
    let rt = runtime(&directory, &upstream_url, &["b"]).await;
    let (proxy, server) = serve(crate::router(rt.clone())).await;
    let client = wreq::Client::new();
    let send = |path: &str| {
        client
            .post(format!("{proxy}{path}"))
            .header("user-agent", "Python-urllib/3.13")
            .header("authorization", "Bearer test-key")
            .body(SEARCH)
            .send()
    };
    let first = send("/v1/alpha/search").await.unwrap();
    assert_eq!(first.status().as_u16(), 403);
    let text = first.text().await.unwrap();
    let cooldowns = rt.cooldowns("b-oauth.json");
    let second = send("/backend-api/codex/alpha/search").await.unwrap();
    assert_eq!(second.status().as_u16(), 200);
    assert!(cooldowns.is_empty(), "{cooldowns:?}");
    assert!(
        text.contains("The upstream's web protection refused the request."),
        "{text}"
    );
    assert!(!text.contains("html"), "{text}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (_, headers, _) in seen.iter() {
        assert_eq!(headers["authorization"], "Bearer at-b");
        assert!(headers["user-agent"].to_str().unwrap().starts_with("codex-tui/"));
    }
    server.abort();
    upstream_server.abort();
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn codex_retry_after_keeps_the_account_cooling() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let (url, upstream) = serve(axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            count.fetch_add(1, Ordering::Relaxed);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "90"), ("content-type", "application/json")],
                    r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
                )
            }
        }),
    ))
    .await;
    let rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [test-key]}}\n\
         api-keys:\n  codex:\n    - name: plain\n      base-url: {url}\n      \
         keys: [{{api-key: sk-FAKE}}]\n      models: [{{name: gpt-5.5}}]\n"
    ))
    .await;
    let (proxy, server) = serve(crate::router(rt)).await;
    let client = wreq::Client::new();
    let send = || {
        client
            .post(format!("{proxy}/v1/responses"))
            .header("authorization", "Bearer test-key")
            .header("content-type", "application/json")
            .body(r#"{"model":"gpt-5.5","input":"hello"}"#)
            .send()
    };
    let first = send().await.unwrap();
    assert_eq!(first.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(first.text().await.unwrap().contains("slow down"));
    let second = send().await.unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = second.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((85..=90).contains(&wait), "cooldown was {wait}s");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    server.abort();
    upstream.abort();
}
