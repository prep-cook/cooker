//! Latency the proxy adds before the first byte on the Claude route. Loopback only: run it
//! inside `unshare -rn` (bench/latency.sh).
//!
//!   cargo run --release -p ck-server --example claude_latency -- apikey
//!
//! One process, one monotonic clock. The proxy (the served application's router and
//! layers, listener and Claude executor) runs on its own Tokio runtime; a mock Anthropic
//! upstream and a keep-alive client run on a second one. `apikey`, the one mode, uses a
//! Claude API key whose `base-url` is a plain HTTP mock.
//!
//! For each body size and concurrency it sends the same requests straight to the mock
//! (the baseline) and through the proxy, and prints one JSON line per run:
//! - `up_first`: client start to the mock's request handler (the request head arrived);
//! - `up_done`: client start to the whole request body read by the mock;
//! - `client_first`: client start to the first response body byte at the client;
//! - `stages` (concurrency 1 only): medians of the spans between the client start, the
//!   proxy's `cpa_latency` trace mark for "upstream request ready" and the mock's
//!   timestamps;
//! - `new_upstream_conns`: TCP connections the mock accepted during the measured
//!   requests, and `conn_setup_p50_ms`, the median server-side setup time after `accept()`
//!   returned, next to nothing without TLS. The TCP connect itself is not included;
//! - `process_vmhwm_kb`: this process's peak resident memory so far (proxy, mock and
//!   client together), so an upper bound on the proxy's own peak.
//!
//! Environment: N (requests per run, default 200), SIZES (bytes, default
//! 5000,50000,300000,2000000), CONC (default 1,8), WARMUP (default 20 requests).
//! CACHE_TELEMETRY=on|off enables usage statistics with telemetry on/off;
//! MEDIA=1 uses a synthetic base64 image; UNRELATED_STREAM=1 measures a 10 ms
//! unrelated stream's inter-chunk gaps under load; WORKERS defaults to 4.

#[path = "claude_latency/bodies.rs"]
mod bodies;
#[path = "../tests/support/boot.rs"]
mod boot;
#[path = "claude_latency/load.rs"]
mod load;
#[path = "claude_latency/mock.rs"]
mod mock;
#[path = "claude_latency/stages.rs"]
mod stages;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ck_server::management::api::{self, Management, Options};
use serde_json::{Value, json};

use load::{Target, ms, pct, run, summarize};
use mock::Mock;

const KEY: &str = "sk-bench-client-key";
const MODEL: &str = "claude-sonnet-4-5-20250929";

/// `VmHWM` of this process from /proc, in KB (0 where /proc is missing).
fn vmhwm_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Whole harness CPU (proxy + mock + client), not a proxy-only estimate.
fn cpu_ms() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    ms(usage.ru_utime) + ms(usage.ru_stime)
}

fn env_list(name: &str, default: &str) -> Vec<usize> {
    std::env::var(name)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect()
}

struct Settings {
    n: usize,
    warmup: usize,
    sizes: Vec<usize>,
    concs: Vec<usize>,
    telemetry: Option<String>,
    workers: usize,
}

impl Settings {
    fn from_env() -> Self {
        let telemetry = std::env::var("CACHE_TELEMETRY").ok();
        assert!(telemetry.as_deref().is_none_or(|v| matches!(v, "on" | "off")));
        let number = |name: &str, default| std::env::var(name).ok().map_or(default, |v| v.parse().unwrap());
        Settings {
            n: number("N", 200),
            warmup: number("WARMUP", 20),
            sizes: env_list("SIZES", "5000,50000,300000,2000000"),
            concs: env_list("CONC", "1,8"),
            telemetry,
            workers: number("WORKERS", 4),
        }
    }
}

/// Serves the proxy for one Claude API key whose upstream is the mock at `upstream`, with
/// the layers `cooker::app` puts around the API and the management routes.
async fn start_proxy(upstream: SocketAddr, telemetry: Option<&str>, dir: &Path) -> (SocketAddr, boot::Booted) {
    let mut yaml = format!("access:\n  api-keys:\n    - {KEY}\nrouting:\n  retry:\n    request-retry: 0\n");
    if let Some(value) = telemetry {
        // The records are read after each run, so keep them for the longest the queue allows.
        yaml.push_str(&format!(
            "observability:\n  usage:\n    usage-statistics-enabled: true\n    redis-usage-queue-retention-seconds: 3600\n    claude-cache-telemetry: {}\n",
            value == "on"
        ));
    }
    yaml.push_str(&format!(
        "api-keys:\n  claude:\n  - name: claude-1\n    base-url: http://{upstream}\n    models:\n      - name: {MODEL}\n        alias: {MODEL}\n    keys:\n      - api-key: sk-ant-api03-FAKE-bench-key\n"
    ));
    let booted = boot::boot(dir, &yaml, Vec::new()).await;
    let rt = booted.runtime.clone();
    rt.start_model_updater(true);
    let options = Options {
        log_dir: Some(dir.join("logs")),
        management_password: Some(String::new()),
        update_check_disabled: Some(true),
        ..Default::default()
    };
    let management = Management::with_options(rt.clone(), booted.config_store.clone(), options);
    // After the management routes, which switch the queue off without a management key.
    rt.usage_queue().configure(true, &rt.config());
    let app = ck_server::app(rt.clone(), api::router(management.clone()));
    let app = ck_server::net::safe_mode::router(&rt, app);
    let app = app.layer(axum::middleware::from_fn(api::cors));
    let app = ck_server::observability::error_log::router(&management, app);
    let app = ck_server::http::body_limit::layer(&rt, app);
    let app = ck_server::observability::api::router(&rt, app);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let app = ck_server::net::heap_trim::layer(app);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(ck_server::net::listener::serve(
        listener,
        app,
        None,
        management,
        std::future::pending(),
    ));
    (addr, booted)
}

/// Checks that the telemetry toggle took effect on the records the proxy run left.
fn check_telemetry(booted: &boot::Booted, settings: &Settings, conc: usize, body: usize, summary: &mut Value) {
    let records: Vec<Value> = booted
        .runtime
        .usage_queue()
        .pop_oldest(usize::MAX)
        .iter()
        .map(|r| serde_json::from_slice(r).unwrap())
        .collect();
    let on = settings.telemetry.as_deref() == Some("on");
    let count = records.iter().filter(|r| r.get("claude_cache").is_some()).count();
    assert_eq!(count > 0, on, "the measured telemetry toggle took effect");
    let large = records
        .iter()
        .filter(|r| {
            r.get("claude_cache").is_some()
                && r["upstream_request_bytes"].as_u64().unwrap_or(0) >= (body * 9 / 10) as u64
        })
        .count();
    if on {
        assert_eq!(
            large,
            (settings.warmup.max(conc).div_ceil(conc) + settings.n.div_ceil(conc)) * conc,
            "each measured and warmup payload produced final-wire telemetry"
        );
    }
    if std::env::var("MEDIA").as_deref() == Ok("1") && count > 0 {
        assert!(records.iter().any(|r| r["claude_cache"]["media_present"] == true));
    }
    summary["large_payload_telemetry_records"] = json!(large);
    summary["telemetry_records_including_warmup"] = json!(count);
}

struct Bench {
    settings: Settings,
    mock: Arc<Mock>,
    booted: boot::Booted,
    direct: Arc<Target>,
    proxied: Arc<Target>,
    next_id: Arc<AtomicUsize>,
}

impl Bench {
    /// Warms up, then measures one body size at one concurrency against `target`.
    async fn measure(&self, target: &Arc<Target>, template: &Arc<String>, conc: usize) -> Value {
        let Settings { n, warmup, .. } = self.settings;
        run(
            target.clone(),
            template.clone(),
            warmup.max(conc),
            conc,
            self.next_id.clone(),
        )
        .await;
        let conns_before = self.mock.conns.load(Ordering::Relaxed);
        let setups_before = self.mock.setups.lock().unwrap().len();
        let cpu_before = cpu_ms();
        let result = run(target.clone(), template.clone(), n, conc, self.next_id.clone()).await;
        let cpu = cpu_ms() - cpu_before;
        let mut summary = summarize(&result, &self.mock);
        summary["process_cpu_ms"] = json!(cpu);
        let mut setups: Vec<f64> = self.mock.setups.lock().unwrap()[setups_before..]
            .iter()
            .map(|d| ms(*d))
            .collect();
        summary["new_upstream_conns"] = json!(self.mock.conns.load(Ordering::Relaxed) - conns_before);
        summary["conn_setup_p50_ms"] = json!(pct(&mut setups, 0.5));
        summary
    }

    async fn line(&self, template: &Arc<String>, conc: usize) -> Value {
        let settings = &self.settings;
        let mut line = serde_json::Map::new();
        line.insert("mode".into(), json!("apikey"));
        line.insert("size".into(), json!(template.len()));
        line.insert("conc".into(), json!(conc));
        line.insert("n".into(), json!(settings.n));
        line.insert("cache_telemetry".into(), json!(settings.telemetry));
        line.insert("media".into(), json!(std::env::var("MEDIA").as_deref() == Ok("1")));
        line.insert("proxy_workers".into(), json!(settings.workers));
        let direct = self.measure(&self.direct, template, conc).await;
        line.insert("direct".into(), direct);
        let mut proxied = self.measure(&self.proxied, template, conc).await;
        if settings.telemetry.is_some() {
            check_telemetry(&self.booted, settings, conc, template.len(), &mut proxied);
        }
        line.insert("proxy".into(), proxied);
        // The whole process (proxy, mock and client) so far: an upper bound on the
        // proxy's own peak.
        line.insert("process_vmhwm_kb".into(), json!(vmhwm_kb()));
        Value::Object(line)
    }
}

fn target(url: String) -> Arc<Target> {
    Arc::new(Target {
        client: wreq::Client::builder().no_proxy().build().unwrap(),
        url,
    })
}

fn main() {
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let mode = std::env::args().nth(1).unwrap_or_else(|| "apikey".into());
    assert_eq!(mode, "apikey", "mode: apikey");
    let settings = Settings::from_env();
    let marks = tracing_subscriber::filter::Targets::new().with_target("cpa_latency", tracing::Level::TRACE);
    tracing_subscriber::registry()
        .with(stages::Probe.with_filter(marks))
        .init();

    let workers = |n, name: &str| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(n)
            .thread_name(name)
            .enable_all()
            .build()
            .unwrap()
    };
    let proxy_rt = workers(settings.workers, "proxy-worker");
    let load_rt = workers(4, "load-worker");

    let mock = Arc::new(Mock::default());
    let mock_addr = load_rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(mock::serve_mock(listener, mock.clone()));
        addr
    });

    let dir = tempfile::tempdir().unwrap();
    let telemetry = settings.telemetry.as_deref();
    let (proxy_addr, booted) = proxy_rt.block_on(start_proxy(mock_addr, telemetry, dir.path()));

    let bench = Bench {
        settings,
        mock,
        booted,
        direct: target(format!("http://{mock_addr}/v1/messages")),
        proxied: target(format!("http://{proxy_addr}/v1/messages")),
        next_id: Arc::new(AtomicUsize::new(1)),
    };
    load_rt.block_on(async {
        for &size in &bench.settings.sizes {
            let template = Arc::new(bodies::conversation(size));
            for &conc in &bench.settings.concs {
                println!("{}", bench.line(&template, conc).await);
            }
        }
    });
}
