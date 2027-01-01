//! Catalog source policy and first-use wake on HTTP Responses and upgraded WS turns.

use std::time::Duration;

use ck_provider::registry::{self, MODELS_JSON, codex_client_models, devin};
use codex_client_models::CLIENT_MODELS_JSON;

use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;

const DEADLINE: Duration = Duration::from_secs(5);
const ORDINARY: &str = "fixture/1";
const CODEX: &str = "codex_cli_rs/0.130.0";

fn effective_values(runtime: &Runtime) -> ([String; 4], [bool; 4]) {
    let running = runtime.model_updater.running.lock().unwrap();
    let running = running.as_ref().expect("model updater is not running");
    (
        std::array::from_fn(|i| running.sources[i].value.clone()),
        std::array::from_fn(|i| running.sources[i].pending),
    )
}

fn custom_catalogs() -> [Vec<u8>; 3] {
    let mut general: serde_json::Value = serde_json::from_str(MODELS_JSON).unwrap();
    general["claude"][0]["id"] = "claude-local-model-override".into();
    general["meta"][0]["id"] = "local-model-meta-override".into();
    let mut codex: serde_json::Value = serde_json::from_str(CLIENT_MODELS_JSON).unwrap();
    codex["models"][0]["base_instructions"] = "local-model-override instructions".into();
    [
        serde_json::to_vec(&general).unwrap(),
        serde_json::to_vec(&codex).unwrap(),
        br#"{"devin":[{"id":"devin/local-model-override","display_name":"Local override"}]}"#.to_vec(),
    ]
}

struct LocalCatalogs(std::path::PathBuf);

impl Drop for LocalCatalogs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = registry::refresh_catalog(MODELS_JSON);
        let _ = codex_client_models::load(CLIENT_MODELS_JSON.as_bytes());
        let _ = devin::global().load(devin::EMBEDDED, "test cleanup");
    }
}

async fn wait_for_catalogs(embedded: bool, [general, codex, devin]: &[Vec<u8>; 3]) {
    let expected_general = if embedded { MODELS_JSON.as_bytes() } else { general };
    let expected_codex = if embedded { CLIENT_MODELS_JSON.as_bytes() } else { codex };
    let expected_devin = if embedded { devin::EMBEDDED } else { devin };
    let sections: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(expected_general).unwrap();
    timeout(DEADLINE, async {
        loop {
            let current = registry::pinned();
            let general_matches = sections.iter().all(|(name, models)| {
                let raw = current.channel(name).iter().map(|model| &model.raw);
                raw.eq(models
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|model| model.as_object().unwrap()))
            });
            if general_matches
                && codex_client_models::snapshot().0.as_slice() == expected_codex
                && devin::global().snapshot().0 == expected_devin
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("catalogs did not publish (embedded={embedded})"));
}

struct Fixture {
    runtime: Arc<Runtime>,
    client: wreq::Client,
    base: String,
    fetched: Arc<Notify>,
    listener: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        let fetched = Arc::new(Notify::new());
        let observed = fetched.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let yaml = format!(
            "client: {{codex: {{optimize-multi-agent-v2: true}}}}\n\
             models: {{catalog: '{base}/models', devin-catalog: '{base}/devin', prices: off}}\n"
        );
        let runtime = crate::testing::runtime(&yaml).await;
        assert!(runtime.config().catalog_sources()[1].is_empty());
        assert!(runtime.store().snapshot().is_empty());
        runtime.model_updater.default_sources.lock().unwrap()[Catalog::Codex as usize] = Some(format!("{base}/codex"));
        let app = crate::router(runtime.clone())
            .route(
                "/models",
                axum::routing::get(|| async { ck_provider::registry::MODELS_JSON }),
            )
            .route(
                "/devin",
                axum::routing::get(|| async { ck_provider::registry::devin::EMBEDDED }),
            )
            .route(
                "/codex",
                axum::routing::get(move || async move {
                    observed.notify_one();
                    CLIENT_MODELS_JSON
                }),
            );
        let listener = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        runtime.start_model_updater(false);
        let client = wreq::Client::builder().no_proxy().timeout(DEADLINE).build().unwrap();
        Self {
            runtime,
            client,
            base,
            fetched,
            listener,
        }
    }

    async fn http(&self, user_agent: &str) {
        let response = self
            .client
            .post(format!("{}/v1/responses", self.base))
            .header("user-agent", user_agent)
            .header("content-type", "application/json")
            .body(r#"{"model":"unregistered","input":"test"}"#)
            .send()
            .await
            .unwrap();
        // This request enters Flow but cannot dispatch to any provider.
        assert!(!response.status().is_success());
    }

    async fn socket(&self, user_agent: &str) -> wreq::ws::WebSocket {
        self.client
            .websocket(format!("{}/v1/responses", self.base))
            .header("user-agent", user_agent)
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap()
    }

    fn assert_pending(&self) {
        let running = self.runtime.model_updater.running.lock().unwrap();
        assert!(running.as_ref().unwrap().sources[Catalog::Codex as usize].pending);
    }

    async fn assert_fetched_and_stop(self) {
        timeout(DEADLINE, self.fetched.notified())
            .await
            .expect("eligible Responses traffic did not wake Codex");
        self.listener.abort();
        timeout(DEADLINE, self.runtime.finish_shutdown())
            .await
            .unwrap()
            .unwrap();
    }
}

/// Go TestEffectiveCatalogSources: only empty sources become `embed`; explicit
/// file and URL spellings win in either mode, and defaults are unchanged without it.
#[test]
fn effective_sources_match_go() {
    let explicit = "https://example.com/catalog.json";
    for local in [false, true] {
        for mask in 0..16 {
            let sources: [String; 4] = std::array::from_fn(|i| {
                if mask & (1 << i) == 0 {
                    String::new()
                } else {
                    explicit.to_owned()
                }
            });
            let got = effective_sources(sources.clone(), local);
            for (index, given) in sources.iter().enumerate() {
                let want = if local && given.is_empty() { EMBED } else { given };
                assert_eq!(got[index], want, "local={local} mask={mask} catalog={index}");
            }
        }
    }
}

#[tokio::test]
async fn local_model_restores_all_embedded_catalogs_after_explicit_sources_publish() {
    let _serial = crate::testing::CATALOGS.lock().await;
    let bytes = custom_catalogs();
    let dir = LocalCatalogs(std::env::temp_dir().join(format!("ck-local-model-{}", uuid::Uuid::new_v4().simple())));
    std::fs::create_dir(&dir.0).unwrap();
    let file = dir.0.join("codex.json");
    std::fs::write(&file, &bytes[1]).unwrap();
    let app = axum::Router::new()
        .route(
            "/models",
            axum::routing::get({
                let data = bytes[0].clone();
                || async move { data }
            }),
        )
        .route(
            "/devin",
            axum::routing::get({
                let data = bytes[2].clone();
                || async move { data }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Start from previously published bytes, not the initial state of the provider stores.
    for (catalog, data) in Catalog::ALL.into_iter().zip(&bytes) {
        catalog.publish(data).unwrap();
    }
    let runtime = crate::testing::runtime("").await;
    assert!(runtime.config().catalog_sources().iter().all(String::is_empty));
    // No test default is injected: scheduling any unset source as remote would panic
    // before I/O. Also check Codex and Devin are not waiting lazily for a provider wake.
    runtime.start_model_updater(true);
    let embedded = || ([EMBED.into(), EMBED.into(), EMBED.into(), EMBED.into()], [false; 4]);
    assert_eq!(effective_values(&runtime), embedded());
    wait_for_catalogs(true, &bytes).await;

    let explicit = ck_config::Config::parse(&format!(
        "models:\n  catalog: '{base}/models'\n  codex-catalog: {}\n  devin-catalog: '{base}/devin'\n",
        serde_json::to_string(&file).unwrap()
    ))
    .unwrap();
    let expected = effective_sources(explicit.catalog_sources(), true);
    assert!(runtime.publish_config(explicit));
    assert_eq!(effective_values(&runtime), (expected, [false; 4]));
    wait_for_catalogs(false, &bytes).await;

    assert!(runtime.publish_config(ck_config::Config::parse("").unwrap()));
    assert_eq!(effective_values(&runtime), embedded());
    runtime.wake_codex_catalog();
    wait_for_catalogs(true, &bytes).await;
    timeout(DEADLINE, runtime.finish_shutdown()).await.unwrap().unwrap();
    server.abort();
}

#[tokio::test]
async fn responses_http_wakes_default_codex_catalog_on_first_eligible_request() {
    let _serial = crate::testing::CATALOGS.lock().await;
    let fixture = Fixture::start().await;
    let rejected = fixture
        .client
        .post(format!("{}/v1/responses", fixture.base))
        .header("user-agent", CODEX)
        .header("content-type", "application/json")
        .header("content-encoding", "zstd")
        .body("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status().as_u16(), 400);
    fixture.assert_pending();
    assert!(
        timeout(Duration::from_millis(100), fixture.fetched.notified())
            .await
            .is_err()
    );
    fixture.http(ORDINARY).await;
    fixture.assert_pending();
    fixture.http(CODEX).await;
    fixture.assert_fetched_and_stop().await;
}

async fn turn(socket: &mut wreq::ws::WebSocket) {
    use wreq::ws::message::Message;
    socket
        .send(Message::text(
            r#"{"type":"response.create","model":"unregistered","input":"test"}"#,
        ))
        .await
        .unwrap();
    let reply = timeout(DEADLINE, socket.recv()).await.unwrap().unwrap().unwrap();
    assert!(matches!(reply, Message::Text(_)));
}

#[tokio::test]
async fn responses_websocket_wakes_default_codex_catalog_on_first_eligible_turn() {
    let _serial = crate::testing::CATALOGS.lock().await;
    let fixture = Fixture::start().await;
    let mut socket = fixture.socket(ORDINARY).await;
    turn(&mut socket).await;
    fixture.assert_pending();
    drop(socket);
    let mut socket = fixture.socket(CODEX).await;
    fixture.assert_pending(); // A handshake alone is not a turn.
    turn(&mut socket).await;
    drop(socket);
    fixture.assert_fetched_and_stop().await;
}

#[tokio::test]
async fn antigravity_successor_waits_for_previous_reader_to_drop() {
    struct DropSignal(Arc<Notify>);
    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    let _serial = crate::testing::CATALOGS.lock().await;
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let (started, dropped, next) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    );
    let a = tokio::spawn(run_antigravity(first.clone(), {
        let (started, dropped) = (started.clone(), dropped.clone());
        async move {
            let _signal = DropSignal(dropped);
            started.notify_one();
            std::future::pending().await
        }
    }));
    timeout(DEADLINE, started.notified()).await.unwrap();
    let b = tokio::spawn(run_antigravity(second.clone(), {
        let next = next.clone();
        async move {
            next.notify_one();
            std::future::pending().await
        }
    }));
    assert!(
        timeout(Duration::from_millis(50), next.notified()).await.is_err(),
        "duplicate manifest reader"
    );
    first.cancel();
    timeout(DEADLINE, dropped.notified()).await.unwrap();
    timeout(DEADLINE, next.notified()).await.unwrap();
    timeout(DEADLINE, a).await.unwrap().unwrap();
    second.cancel();
    timeout(DEADLINE, b).await.unwrap().unwrap();
}

#[tokio::test]
async fn model_prices_refresh_reuses_etag_keeps_last_good_list_and_honors_off() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::observability::model_prices::Origin;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use ck_config::model_prices::Rules;

    let _serial = crate::testing::CATALOGS.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let url = "http://127.0.0.1:1/prices";
    let requests = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/prices",
        axum::routing::get(move |headers: HeaderMap| {
            let at = requests.fetch_add(1, Ordering::Relaxed);
            async move {
                if at == 0 {
                    assert!(!headers.contains_key("if-none-match"));
                    return (
                        [("etag", "\"good\"")],
                        r#"{"openai":{"models":{"new-fixture-model":{"cost":{"input":1,"output":2}},"gpt-5.4":{"cost":{"input":6,"output":12}}}}}"#,
                    )
                        .into_response();
                }
                assert_eq!(headers["if-none-match"], "\"good\"");
                match at {
                    1 => StatusCode::NOT_MODIFIED.into_response(),
                    2 => ([("etag", "\"bad\"")], "not JSON").into_response(),
                    3 => ([("etag", "\"bad\"")], "{}").into_response(),
                    _ => ([("etag", "\"bad\"")], vec![b' '; (8 << 20) + 1]).into_response(),
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let runtime = crate::testing::runtime(&format!(
        "models: {{prices: '{url}'}}\nrequests: {{proxy-url: '{proxy}'}}\n"
    ))
    .await;
    let weak = Arc::downgrade(&runtime);
    let stop = CancellationToken::new();
    let mut etag = None;
    let state = || runtime.costs.list.read().unwrap().clone();
    let read = |model| state().resolve("codex", model, 0, &Rules::default(), None);
    let model = "new-fixture-model";
    assert_eq!(read(model).price, None);
    for at in 0..5 {
        refresh(&weak, Refresh::Prices, url, url, &stop, false, &mut etag).await;
        assert_eq!(etag.as_deref(), Some("\"good\""));
        assert_eq!(state().source(), url);
        assert!(state().updated_at().is_some());
        assert_eq!(state().error.is_some(), at >= 2);
        assert_eq!(
            read(model).price,
            Some([1_000_000_000, 2_000_000_000, 1_000_000_000, 1_000_000_000])
        );
        assert_eq!(read(model).origin, Some(Origin::List));
        assert_eq!(read("gpt-5.4").origin, Some(Origin::List));
        assert_eq!(read("gpt-5.4").price.unwrap()[0], 6_000_000_000);
        // The default main model of images: the bundled list must price it.
        assert_eq!(read("gpt-5.6-luna").origin, Some(Origin::BuiltIn));
    }
    assert!(runtime.publish_config(ck_config::Config::parse("models: {prices: off}").unwrap()));
    runtime.start_model_updater(true);
    assert_eq!(state().source(), "built_in");
    assert_eq!(state().error, None);
    assert_eq!(state().updated_at(), None);
    assert_eq!(read(model).price, None);
    assert_eq!(read("gpt-5.4").price.unwrap()[0], 2_500_000_000);
    timeout(DEADLINE, runtime.finish_shutdown()).await.unwrap().unwrap();
    server.abort();
}

#[tokio::test]
async fn model_prices_read_an_explicit_file_with_local_model_and_stop_when_switched_off() {
    let _serial = crate::testing::CATALOGS.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prices.json");
    std::fs::write(
        &file,
        br#"{"openai":{"models":{"fixture-local":{"cost":{"output":5}}}}}"#,
    )
    .unwrap();
    let source = serde_json::to_string(&file).unwrap();
    let configured = format!("models: {{prices: {source}}}");
    let runtime = crate::testing::runtime(&configured).await;
    runtime.start_model_updater(true);
    let state = || runtime.costs.list.read().unwrap().clone();
    timeout(DEADLINE, async {
        while state().updated_at().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let rules = ck_config::model_prices::Rules::default();
    let read = || state().resolve("codex", "fixture-local", 0, &rules, None).price;
    assert_eq!(state().source(), file.to_str().unwrap());
    assert_eq!(read(), Some([0, 5_000_000_000, 0, 0]));
    assert!(runtime.publish_config(ck_config::Config::parse("models: {prices: off}").unwrap()));
    assert_eq!(read(), None);
    assert_eq!(state().source(), "built_in");
    timeout(DEADLINE, runtime.finish_shutdown()).await.unwrap().unwrap();
}
