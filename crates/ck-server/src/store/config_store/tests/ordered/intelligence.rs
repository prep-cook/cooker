//! Artificial Analysis rounds against configuration installation.

use super::*;

fn aa_rated(index: f64) -> Json {
    json!({
        "name": "Ranked",
        "evaluations": {"artificial_analysis_intelligence_index": index},
        "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": 1}}
    })
}

fn aa_cache_bytes(fetched_at: u64, index: f64) -> Vec<u8> {
    serde_json::to_vec(&json!({"fetchedAt": fetched_at, "data": [aa_rated(index)]})).unwrap()
}

fn aa_config(strategy: &str, url: &str, key: &str, cache: &Path) -> String {
    format!(
        "routing: {{strategy: {strategy}}}\nartificial-analysis: {{url: '{url}', api-key: '{key}', cache-file: '{}'}}\n",
        cache.display()
    )
}

fn aa_executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

async fn aa_wait<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("AA witness timed out")
}

struct AaServer {
    url: String,
    hits: Arc<std::sync::atomic::AtomicUsize>,
    hit_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    task: tokio::task::JoinHandle<()>,
}

async fn aa_serve(
    app: axum::Router,
    hits: Arc<std::sync::atomic::AtomicUsize>,
    rx: tokio::sync::mpsc::UnboundedReceiver<()>,
) -> AaServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    AaServer {
        url,
        hits,
        hit_rx: rx,
        task,
    }
}

async fn aa_counting_server() -> AaServer {
    use std::sync::atomic::Ordering;
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().fallback({
        let (hits, tx) = (hits.clone(), tx);
        move |request: axum::extract::Request| async move {
            assert_eq!(request.uri().query(), Some("page=1"));
            hits.fetch_add(1, Ordering::Relaxed);
            tx.send(()).unwrap();
            axum::Json(json!({"data": [aa_rated(70.0)]}))
        }
    });
    aa_serve(app, hits, rx).await
}

async fn aa_held_server() -> (AaServer, tokio::sync::watch::Sender<bool>) {
    use std::sync::atomic::Ordering;
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = tokio::sync::watch::channel(false);
    let app = axum::Router::new().fallback({
        let (hits, tx) = (hits.clone(), tx);
        move |_request: axum::extract::Request| {
            let (hits, tx, mut held) = (hits.clone(), tx.clone(), held.clone());
            async move {
                hits.fetch_add(1, Ordering::Relaxed);
                tx.send(()).unwrap();
                held.wait_for(|released| *released).await.unwrap();
                axum::Json(json!({"data": [aa_rated(70.0)]}))
            }
        }
    });
    (aa_serve(app, hits, rx).await, release)
}

fn aa_failing_installer(
    store: &Arc<ConfigStore>,
    fail: Arc<std::sync::atomic::AtomicBool>,
) -> ConfigurationSubscription {
    store
        .install_configuration(move |view| {
            use std::sync::atomic::Ordering;
            if view.change == ConfigurationChange::Committed && fail.load(Ordering::SeqCst) {
                anyhow::bail!("private required projection failure");
            }
            Ok(())
        })
        .unwrap()
}

fn aa_index(rt: &Arc<crate::Runtime>, model: &str) -> f64 {
    rt.aa_benchmarks.snapshot().unwrap().variants(model)[0].index
}

#[test]
fn aa_source_activates_only_after_managed_installation_succeeds() {
    aa_executor().block_on(aa_activation_withheld());
}

async fn aa_activation_withheld() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = Fixture::new();
    let mut server = aa_counting_server().await;
    let key = uuid::Uuid::new_v4().simple().to_string();
    let cache = f.dir.join("aa-cache.json");
    let yaml = aa_config("fill-first", &server.url, &key, &cache);
    let fail = Arc::new(AtomicBool::new(true));
    let required = aa_failing_installer(&f.store, fail.clone());
    let mut plans = f.rt.aa_benchmarks.planned();
    f.rt.start_aa_benchmarks();
    aa_wait(plans.changed()).await.unwrap();
    assert!(
        plans.borrow_and_update().is_none(),
        "a keyless source must not schedule"
    );
    assert!(
        f.store.import_yaml(&yaml, "test", "").is_err(),
        "incomplete projection acknowledged"
    );
    // Once the worker has replanned the installed generation its success is still
    // withheld: no round may be scheduled, requested, loaded or written.
    aa_wait(plans.changed()).await.unwrap();
    assert!(plans.borrow_and_update().is_none(), "AA planned a fetch while withheld");
    assert_eq!(
        server.hits.load(Ordering::Relaxed),
        0,
        "AA requested the new source while withheld"
    );
    assert!(f.rt.aa_benchmarks.snapshot().is_none());
    assert!(!cache.exists(), "AA wrote its cache while withheld");
    fail.store(false, Ordering::SeqCst);
    assert!(!f.store.import_yaml(&yaml, "test", "").unwrap().written);
    // Recovery delivers the ordinary notification: exactly one refresh is permitted.
    aa_wait(server.hit_rx.recv()).await.unwrap();
    assert_eq!(server.hits.load(Ordering::Relaxed), 1);
    while f.rt.aa_benchmarks.snapshot().is_none() {
        aa_wait(plans.changed()).await.unwrap();
    }
    assert_eq!(aa_index(&f.rt, "Ranked"), 70.0);
    let written: Json = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    assert!(
        written["fetchedAt"].as_u64().unwrap() > 0,
        "recovered round was not persisted"
    );
    assert_eq!(server.hits.load(Ordering::Relaxed), 1, "recovery repeated the refresh");
    f.rt.clone().finish_shutdown().await.unwrap();
    assert_eq!(server.hits.load(Ordering::Relaxed), 1);
    server.task.abort();
    drop(required);
    f.finish();
}

#[test]
fn aa_superseded_generation_cannot_publish_into_a_withheld_installation() {
    aa_executor().block_on(aa_superseded_withheld());
}

async fn aa_superseded_withheld() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = Fixture::new();
    let (mut server, release) = aa_held_server().await;
    let key = uuid::Uuid::new_v4().simple().to_string();
    let cache = f.dir.join("aa-cache.json");
    let stale = aa_cache_bytes(0, 40.0);
    std::fs::write(&cache, &stale).unwrap();
    f.store
        .import_yaml(&aa_config("round-robin", &server.url, &key, &cache), "test", "")
        .unwrap();
    let yaml = aa_config("fill-first", &server.url, &key, &cache);
    let mut plans = f.rt.aa_benchmarks.planned();
    f.rt.start_aa_benchmarks();
    // The first round starts on the stale cache and is held inside the fetch.
    aa_wait(server.hit_rx.recv()).await.unwrap();
    assert_eq!(aa_index(&f.rt, "Ranked"), 40.0);
    let _ = plans.borrow_and_update();
    let superseded = f.rt.aa_benchmarks.generation();
    let fail = Arc::new(AtomicBool::new(true));
    let required = aa_failing_installer(&f.store, fail.clone());
    // A structurally unchanged AA source still supersedes the running generation.
    assert!(f.store.import_yaml(&yaml, "test", "").is_err());
    release.send_replace(true);
    aa_wait(plans.changed()).await.unwrap();
    assert!(plans.borrow_and_update().is_none(), "AA planned a fetch while withheld");
    assert_eq!(
        server.hits.load(Ordering::Relaxed),
        1,
        "the unchanged source refetched while withheld"
    );
    assert_eq!(
        aa_index(&f.rt, "Ranked"),
        40.0,
        "the superseded round published while withheld"
    );
    assert_eq!(
        std::fs::read(&cache).unwrap(),
        stale,
        "the superseded round rewrote the cache"
    );
    aa_completed_superseded_round_is_fenced(&f, &superseded, &cache, &stale).await;
    fail.store(false, Ordering::SeqCst);
    assert!(!f.store.import_yaml(&yaml, "test", "").unwrap().written);
    // The cache is still stale, so recovery permits exactly one refresh.
    aa_wait(server.hit_rx.recv()).await.unwrap();
    assert_eq!(server.hits.load(Ordering::Relaxed), 2);
    while aa_index(&f.rt, "Ranked") != 70.0 {
        aa_wait(plans.changed()).await.unwrap();
    }
    assert_eq!(server.hits.load(Ordering::Relaxed), 2, "recovery repeated the refresh");
    let written: Json = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    assert!(written["fetchedAt"].as_u64().unwrap() > 0);
    f.rt.clone().finish_shutdown().await.unwrap();
    assert_eq!(server.hits.load(Ordering::Relaxed), 2);
    server.task.abort();
    drop(required);
    f.finish();
}

async fn aa_completed_superseded_round_is_fenced(
    f: &Fixture,
    superseded: &Arc<crate::inference::model_router::Generation>,
    cache: &Path,
    stale: &[u8],
) {
    let model = serde_json::from_value(aa_rated(70.0)).unwrap();
    assert!(
        crate::inference::model_router::finish_round(&Arc::downgrade(&f.rt), superseded, Ok(vec![model]))
            .await
            .is_none(),
        "a completed superseded round published into the withheld interval"
    );
    assert_eq!(aa_index(&f.rt, "Ranked"), 40.0);
    assert_eq!(std::fs::read(cache).unwrap(), stale);
}
