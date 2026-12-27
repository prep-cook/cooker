use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use super::*;

const DEADLINE: Duration = Duration::from_secs(10);

struct CacheDir(PathBuf);

impl CacheDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aa-cache-{}", uuid::Uuid::new_v4().simple()));
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("aa.json")
    }

    fn stale(&self) -> Vec<u8> {
        let file = File {
            fetched_at: 0,
            data: vec![rated(40.0)],
        };
        let bytes = serde_json::to_vec(&file).unwrap();
        std::fs::write(self.path(), &bytes).unwrap();
        bytes
    }
}

impl Drop for CacheDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn rated(index: f64) -> Model {
    serde_json::from_value(serde_json::json!({
        "name": "Ranked",
        "evaluations": {"artificial_analysis_intelligence_index": index},
        "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": 1}}
    }))
    .unwrap()
}

fn config(url: &str, key: &str, cache: &CacheDir) -> String {
    format!(
        "artificial-analysis: {{url: '{url}', api-key: '{key}', cache-file: '{}'}}",
        cache.path().display()
    )
}

async fn listen(app: Router) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

async fn next_plan(changes: &mut watch::Receiver<Option<Instant>>) -> Option<Instant> {
    tokio::time::timeout(DEADLINE, changes.changed())
        .await
        .unwrap()
        .unwrap();
    *changes.borrow_and_update()
}

// Keep the paused runtime runnable while localhost I/O and the blocking commit settle.
async fn manual_plan(changes: &mut watch::Receiver<Option<Instant>>, phase: &str) -> Instant {
    let limit = std::time::Instant::now() + DEADLINE;
    while !changes.has_changed().unwrap() {
        assert!(std::time::Instant::now() < limit, "AA {phase} did not settle");
        tokio::task::yield_now().await;
    }
    changes.borrow_and_update().expect("round must have a deadline")
}

#[tokio::test]
async fn aa_refresh_keeps_last_good_and_uses_daily_and_retry_deadlines() {
    let calls = Arc::new(AtomicUsize::new(0));
    let key = uuid::Uuid::new_v4().simple().to_string();
    let (url, server) = listen(Router::new().fallback({
        let (key, calls) = (key.clone(), calls.clone());
        move |request: Request| async move {
            assert!(
                request
                    .headers()
                    .get("x-api-key")
                    .is_some_and(|value| value == key.as_str())
            );
            assert_eq!(request.uri().query(), Some("page=1"));
            if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                axum::Json(serde_json::json!({"data": [rated(70.0)]})).into_response()
            } else {
                // Well-formed JSON is not a usable replacement without measured variants.
                axum::Json(serde_json::json!({"data": [{"name": "unrated"}]})).into_response()
            }
        }
    }))
    .await;
    let cache = CacheDir::new();
    let old_bytes = cache.stale();
    let rt = crate::testing::runtime(&config(&url, &key, &cache)).await;
    let pinned = rt.aa_benchmarks.snapshot().unwrap();
    let mut plans = rt.aa_benchmarks.planned();
    tokio::time::pause();
    let now = Instant::now();
    rt.start_aa_benchmarks();
    assert_eq!(manual_plan(&mut plans, "startup").await, now);
    assert_eq!(manual_plan(&mut plans, "initial failure").await, now + RETRY);
    assert_eq!(RETRY, Duration::from_secs(3600));
    assert!(Arc::ptr_eq(&pinned, &rt.aa_benchmarks.snapshot().unwrap()));
    assert_eq!(std::fs::read(cache.path()).unwrap(), old_bytes);
    tokio::time::advance(RETRY - Duration::from_secs(1)).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    tokio::time::advance(Duration::from_millis(1001)).await;
    assert_eq!(manual_plan(&mut plans, "first retry").await, Instant::now() + TTL);
    assert_eq!(TTL, Duration::from_secs(24 * 3600));
    assert_eq!(rt.aa_benchmarks.snapshot().unwrap().variants("Ranked")[0].index, 70.0);
    assert_eq!(pinned.variants("Ranked")[0].index, 40.0);
    assert_ne!(std::fs::read(cache.path()).unwrap(), old_bytes);
    tokio::time::advance(TTL - Duration::from_secs(1)).await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    tokio::time::advance(Duration::from_millis(1001)).await;
    assert_eq!(manual_plan(&mut plans, "daily refresh").await, Instant::now() + RETRY);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    rt.finish_shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn aa_refresh_uses_the_fresh_cache_before_scheduling_fetch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let (url, server) = listen(Router::new().fallback({
        let calls = calls.clone();
        move || async move {
            calls.fetch_add(1, Ordering::Relaxed);
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }))
    .await;
    let cache = CacheDir::new();
    let file = File {
        fetched_at: now_ms(),
        data: vec![rated(40.0)],
    };
    std::fs::write(cache.path(), serde_json::to_vec(&file).unwrap()).unwrap();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let rt = crate::testing::runtime(&config(&url, &key, &cache)).await;
    let catalog = rt.aa_benchmarks.snapshot().expect("fresh cache was not loaded");
    assert_eq!(catalog.variants("Ranked")[0].index, 40.0);
    let mut plans = rt.aa_benchmarks.planned();
    rt.start_aa_benchmarks();
    let delay = next_plan(&mut plans).await.unwrap() - Instant::now();
    assert!(
        delay > TTL - DEADLINE && delay <= TTL,
        "fresh cache did not defer refresh"
    );
    rt.finish_shutdown().await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0, "refreshed a fresh cache");
    server.abort();
}

#[tokio::test]
async fn aa_refresh_atomically_replaces_the_cache_with_private_permissions() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let cache = CacheDir::new();
    let stale = cache.stale();
    let path = cache.path();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut old = std::fs::File::open(&path).unwrap();
    let rt = crate::testing::runtime(&config("http://127.0.0.1:1", "", &cache)).await;
    let source = rt.aa_benchmarks.source.borrow().clone();
    assert_eq!(
        finish_round(&Arc::downgrade(&rt), &source, Ok(vec![rated(70.0)])).await,
        Some(TTL)
    );
    let mut old_bytes = Vec::new();
    old.read_to_end(&mut old_bytes).unwrap();
    assert_eq!(old_bytes, stale, "a reader of the previous file saw new bytes");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(load(&path).unwrap().variants("Ranked")[0].index, 70.0);
    assert_eq!(cache.0.read_dir().unwrap().count(), 1, "temporary cache file remains");
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn aa_refresh_rejects_a_completed_obsolete_config_generation() {
    let cache = CacheDir::new();
    let bytes = cache.stale();
    let yaml = config("http://127.0.0.1:1", "", &cache);
    let rt = crate::testing::runtime(&yaml).await;
    let old = rt.aa_benchmarks.source.borrow().clone();
    assert!(rt.publish_config(Config::parse(&yaml).unwrap()));
    assert!(
        finish_round(&Arc::downgrade(&rt), &old, Ok(vec![rated(70.0)]))
            .await
            .is_none()
    );
    assert_eq!(rt.aa_benchmarks.snapshot().unwrap().variants("Ranked")[0].index, 40.0);
    assert_eq!(std::fs::read(cache.path()).unwrap(), bytes);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn aa_refresh_rejects_a_completed_round_after_shutdown_started() {
    let cache = CacheDir::new();
    let bytes = cache.stale();
    let rt = crate::testing::runtime(&config("http://127.0.0.1:1", "", &cache)).await;
    let source = rt.aa_benchmarks.source.borrow().clone();
    rt.begin_credential_shutdown();
    assert!(
        finish_round(&Arc::downgrade(&rt), &source, Ok(vec![rated(70.0)]))
            .await
            .is_none()
    );
    assert_eq!(rt.aa_benchmarks.snapshot().unwrap().variants("Ranked")[0].index, 40.0);
    assert_eq!(std::fs::read(cache.path()).unwrap(), bytes);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn aa_refresh_cancels_held_io_on_reload_and_drains_on_shutdown() {
    let (sent, mut hits) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (base, server) = listen(Router::new().fallback({
        let release = release.clone();
        move |request: Request| async move {
            sent.send(request.uri().path().to_owned()).unwrap();
            release.notified().await;
            axum::Json(serde_json::json!({"data": [rated(70.0)]}))
        }
    }))
    .await;
    let cache = CacheDir::new();
    let bytes = cache.stale();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let rt = crate::testing::runtime(&config(&format!("{base}/first"), &key, &cache)).await;
    rt.start_aa_benchmarks();
    assert_eq!(
        tokio::time::timeout(DEADLINE, hits.recv()).await.unwrap().as_deref(),
        Some("/first")
    );
    rt.publish_config(Config::parse(&config(&format!("{base}/second"), &key, &cache)).unwrap());
    assert_eq!(
        tokio::time::timeout(DEADLINE, hits.recv()).await.unwrap().as_deref(),
        Some("/second")
    );
    assert_eq!(rt.tasks.len(), 1);
    tokio::time::timeout(DEADLINE, rt.clone().finish_shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(rt.tasks.is_empty());
    release.notify_waiters();
    assert_eq!(rt.aa_benchmarks.snapshot().unwrap().variants("Ranked")[0].index, 40.0);
    assert_eq!(std::fs::read(cache.path()).unwrap(), bytes);
    server.abort();
}

#[tokio::test]
async fn aa_refresh_loads_a_new_cache_path_without_a_key() {
    let initial = CacheDir::new();
    let next = CacheDir::new();
    let bytes = next.stale();
    let rt = crate::testing::runtime(&config("http://127.0.0.1:1", "", &initial)).await;
    let mut plans = rt.aa_benchmarks.planned();
    rt.start_aa_benchmarks();
    assert_eq!(next_plan(&mut plans).await, None);
    assert!(rt.aa_benchmarks.snapshot().is_none());
    assert!(rt.publish_config(Config::parse(&config("http://127.0.0.1:1", "", &next)).unwrap()));
    assert_eq!(next_plan(&mut plans).await, None);
    assert_eq!(rt.aa_benchmarks.snapshot().unwrap().variants("Ranked")[0].index, 40.0);
    assert_eq!(std::fs::read(next.path()).unwrap(), bytes);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn aa_refresh_rejects_truncated_pages_and_redirects() {
    let requests = Arc::new(AtomicUsize::new(0));
    let (url, server) = listen(Router::new().fallback({
        let requests = requests.clone();
        move |request: Request| async move {
            requests.fetch_add(1, Ordering::Relaxed);
            match request.uri().path() {
                "/overflow" => "{\"data\":[]} more".into_response(),
                "/redirect" => (StatusCode::FOUND, [("location", "/other")]).into_response(),
                _ => "not json".into_response(),
            }
        }
    }))
    .await;
    let key = uuid::Uuid::new_v4().simple().to_string();
    let client = proxy::default_client();
    for (path, limit, error) in [
        ("overflow", 11, "body limit exceeded"),
        ("redirect", 32, "unexpected HTTP status"),
        ("other", 32, "unexpected response"),
    ] {
        let url = url::Url::parse(&format!("{url}/{path}")).unwrap();
        let response = fetch_page(&client, &url, &key, limit).await;
        assert_eq!(response.err(), Some(error));
    }
    assert_eq!(requests.load(Ordering::Relaxed), 3, "AA followed a redirect");
    server.abort();
}

#[tokio::test]
async fn aa_refresh_times_out_a_held_page() {
    let (tx, mut hits) = mpsc::unbounded_channel();
    let (url, server) = listen(Router::new().fallback(move || async move {
        tx.send(()).unwrap();
        pending::<StatusCode>().await
    }))
    .await;
    let source = Source {
        key: uuid::Uuid::new_v4().simple().to_string(),
        url,
        cache: None,
    };
    let request = tokio::spawn(async move { fetch(&source).await });
    tokio::time::timeout(DEADLINE, hits.recv()).await.unwrap().unwrap();
    tokio::time::pause();
    tokio::time::advance(PAGE_TIMEOUT - Duration::from_secs(1)).await;
    assert!(!request.is_finished(), "AA timed out before its page deadline");
    tokio::time::advance(Duration::from_millis(1001)).await;
    let result = tokio::time::timeout(DEADLINE, request)
        .await
        .expect("AA page deadline did not fire")
        .unwrap();
    assert_eq!(result.err(), Some("page deadline exceeded"));
    server.abort();
}

#[tokio::test]
async fn aa_refresh_rejects_an_incomplete_catalog_at_the_page_limit() {
    let pages = Arc::new(AtomicUsize::new(0));
    let (url, server) = listen(Router::new().fallback({
        let pages = pages.clone();
        move |request: Request| async move {
            let page = pages.fetch_add(1, Ordering::Relaxed) + 1;
            assert_eq!(request.uri().query().unwrap(), format!("page={page}"));
            axum::Json(serde_json::json!({"data": [rated(70.0)], "pagination": {"has_more": true}}))
        }
    }))
    .await;
    let source = Source {
        key: uuid::Uuid::new_v4().simple().to_string(),
        url,
        cache: None,
    };
    assert_eq!(fetch(&source).await.err(), Some("page limit exceeded"));
    assert_eq!(pages.load(Ordering::Relaxed), 50);
    server.abort();
}

#[tokio::test]
async fn aa_refresh_replaces_only_a_benchmark_cache() {
    let cache = CacheDir::new();
    let other = br#"{"name":"not a cache"}"#;
    for name in ["other.json", "profile"] {
        let path = cache.0.join(name);
        std::fs::write(&path, other).unwrap();
        assert!(!may_replace(&path), "{name}");
    }
    assert!(!may_replace(&cache.0.join(".profile")));
    assert!(may_replace(&cache.path()), "a new cache file");

    std::fs::write(cache.path(), other).unwrap();
    let rt = crate::testing::runtime(&config("http://127.0.0.1:1", "", &cache)).await;
    let source = rt.aa_benchmarks.source.borrow().clone();
    assert_eq!(
        finish_round(&Arc::downgrade(&rt), &source, Ok(vec![rated(70.0)])).await,
        Some(TTL)
    );
    assert_eq!(std::fs::read(cache.path()).unwrap(), other);
    assert_eq!(rt.aa_benchmarks.snapshot().unwrap().variants("Ranked")[0].index, 70.0);
    rt.finish_shutdown().await.unwrap();
}
