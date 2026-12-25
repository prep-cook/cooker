use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use ::pprof::protos::Message as _;

use super::super::native::{Jobs, Output, seconds};
use super::*;

/// The profiler is process-wide; tests that sample take turns.
static SAMPLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn send(jobs: &Jobs, method: Method, target: &str, body: Body) -> (axum::http::response::Parts, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(target)
        .header(header::HOST, DEFAULT_ADDR.to_string())
        .header(
            header::CONTENT_TYPE,
            " Application/X-Www-Form-Urlencoded ; charset=utf-8",
        )
        .body(body)
        .unwrap();
    let (parts, body) = routes::respond(request, DEFAULT_ADDR, DEFAULT_ADDR, jobs)
        .await
        .into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts, body.to_vec())
}

/// Starts sampling through `addr` and returns the connection once the slot is taken.
async fn sampling_on(addr: SocketAddr, jobs: &Jobs) -> TcpStream {
    let mut stream = connect(addr).await;
    let request = format!("GET /debug/pprof/profile?seconds=60 HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    while jobs.cpu.available_permits() > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pprof_cpu_profile_is_decodable_and_exclusive() {
    let _turn = SAMPLING.lock().await;
    let jobs = jobs();
    // Real CPU work runs throughout sampling, not just during native initialization.
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let workload = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            std::hint::black_box((0u64..1000).fold(0u64, |sum, n| sum.wrapping_add(n)));
        }
    });
    let first = tokio::spawn({
        let jobs = jobs.clone();
        async move { send(&jobs, Method::GET, "/debug/pprof/profile?seconds=1", Body::empty()).await }
    });
    while jobs.cpu.available_permits() > 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let (second, _) = send(&jobs, Method::GET, "/debug/pprof/profile?seconds=1", Body::empty()).await;
    assert_eq!(second.status, 503);
    let (first, bytes) = first.await.unwrap();
    stop.store(true, Ordering::Relaxed);
    workload.join().unwrap();
    assert_eq!(first.status, 200);
    assert_eq!(first.headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(first.headers[header::CACHE_CONTROL], "no-store");
    let decoded = ::pprof::protos::Profile::parse_from_bytes(&bytes).unwrap();
    assert!(decoded.duration_nanos > 0);
    assert!(!decoded.sample.is_empty(), "profile did not sample the CPU workload");
    // A form body overrides the query.
    for method in [Method::POST, Method::PUT, Method::PATCH] {
        let request = send(
            &jobs,
            method,
            "/debug/pprof/profile?seconds=30",
            Body::from("seconds=1"),
        );
        let (parts, _) = tokio::time::timeout(Duration::from_secs(10), request).await.unwrap();
        assert_eq!(parts.status, 200);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pprof_disable_and_disconnect_cancel_sampling() {
    let _turn = SAMPLING.lock().await;
    let addr = private_addr();
    let rt = crate::testing::runtime("observability: {}\n").await;
    rt.publish_config(config(true, &addr.to_string()));
    let work = TaskTracker::new();
    let jobs = Jobs::new(work.clone());
    let server = Server::follow(rt.subscribe_config(), CancellationToken::new(), work, jobs.clone());
    let released = || async {
        let slot = tokio::time::timeout(Duration::from_secs(10), jobs.cpu.acquire()).await;
        drop(slot.expect("sampling was not cancelled").unwrap());
    };
    drop(sampling_on(addr, &jobs).await);
    released().await;
    let mut sampling = sampling_on(addr, &jobs).await;
    // A request that is still sending its body ends as well.
    let mut reading = connect(addr).await;
    let head = format!(
        "POST /debug/pprof/symbol HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 3\r\nExpect: 100-continue\r\n\r\n"
    );
    reading.write_all(head.as_bytes()).await.unwrap();
    let mut interim = [0; 25];
    reading.read_exact(&mut interim).await.unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    rt.publish_config(config(false, &addr.to_string()));
    closed(&mut sampling, Duration::from_secs(1)).await;
    closed(&mut reading, Duration::from_secs(1)).await;
    released().await;
    assert_eq!(jobs.symbols.available_permits(), 2);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pprof_native_work_keeps_its_slot_until_it_exits() {
    let addr = private_addr();
    let rt = crate::testing::runtime("observability: {}\n").await;
    rt.publish_config(config(true, &addr.to_string()));
    let work = TaskTracker::new();
    let jobs = Jobs::new(work.clone());
    let server = Server::follow(rt.subscribe_config(), CancellationToken::new(), work, jobs.clone());
    let (entered, running) = tokio::sync::oneshot::channel();
    let (release, paused) = std::sync::mpsc::channel::<()>();
    let slot = jobs.cpu.clone().try_acquire_owned().unwrap();
    let request = tokio::spawn({
        let jobs = jobs.clone();
        async move {
            jobs.run(slot, move |_| {
                entered.send(()).unwrap();
                paused.recv().unwrap();
            })
            .await
        }
    });
    running.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(jobs.cpu.available_permits(), 0);
    // Publications still apply, and a new listener opens while the old job runs.
    let next = private_addr();
    rt.publish_config(config(true, &next.to_string()));
    symbol_on(&mut connect(next).await, next).await;
    refused(addr).await;
    // The slot is refused before a body is read: this one never ends.
    let endless = || Body::from_stream(futures_util::stream::pending::<Result<Vec<u8>, Error>>());
    let request = send(&jobs, Method::POST, "/debug/pprof/profile", endless());
    let (parts, _) = tokio::time::timeout(Duration::from_secs(1), request).await.unwrap();
    assert_eq!(parts.status, 503);
    let shutdown = tokio::spawn(server.shutdown());
    refused(next).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!shutdown.is_finished(), "shutdown did not wait for the native job");
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(jobs.cpu.available_permits(), 1);
}

#[tokio::test]
async fn pprof_native_limits() {
    for (value, expected) in [
        (None, Some(30)),
        (Some("garbage"), Some(30)),
        (Some("0"), Some(30)),
        (Some("-99999999999999999999"), Some(30)),
        (Some("60"), Some(60)),
        (Some("61"), None),
        (Some("99999999999999999999"), None),
    ] {
        assert_eq!(seconds(value.map(|v| v.as_bytes().to_vec())), expected, "{value:?}");
    }
    let jobs = jobs();
    let (parts, _) = send(&jobs, Method::GET, "/debug/pprof/profile?seconds=61", Body::empty()).await;
    assert_eq!(parts.status, 400);
    // Chunked bodies have no Content-Length to check.
    let chunks = |count: usize| {
        let chunk = |_| Ok::<_, Error>(vec![b' '; 1024]);
        Body::from_stream(futures_util::stream::iter((0..count).map(chunk)))
    };
    for (count, expected) in [(8, 200), (9, 413)] {
        let (parts, _) = send(&jobs, Method::POST, "/debug/pprof/symbol", chunks(count)).await;
        assert_eq!(parts.status, expected, "{count} KiB");
    }
    for (count, expected) in [(128, 200), (129, 413)] {
        let target = format!("/debug/pprof/symbol?{}", vec!["0"; count].join("+"));
        let (parts, _) = send(&jobs, Method::GET, &target, Body::empty()).await;
        assert_eq!(parts.status, expected, "{count} addresses");
    }
    let mut output = Output {
        text: String::new(),
        full: false,
    };
    output.write_str(&"a".repeat(64 * 1024)).unwrap();
    assert!(output.write_str("a").is_err());
    assert!(output.full && output.text.len() == 64 * 1024);
    let both = jobs.symbols.clone().try_acquire_many_owned(2).unwrap();
    let (parts, _) = send(&jobs, Method::GET, "/debug/pprof/symbol?1", Body::empty()).await;
    assert_eq!(parts.status, 503);
    drop(both);
}
