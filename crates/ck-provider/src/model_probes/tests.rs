//! Loopback probes and registry publication.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::antigravity::parse;
use super::*;
use crate::proxy::GoClients;

fn executors() -> crate::Executors {
    crate::Executors {
        claude: crate::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    }
}

mod keys;
mod registered;
mod sign_ins;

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

/// What the mock answers a request with the given credential header and path.
#[derive(Clone)]
enum Reply {
    Answer(u16, &'static str),
    /// Answers once the gate is opened.
    Gated(Arc<tokio::sync::Notify>, u16, &'static str),
    /// A redirect to this path.
    Redirect(u16, &'static str),
    /// Sends the status line and headers, then never the body.
    Hang,
}

#[derive(Clone)]
struct Upstream {
    base: String,
    hits: Arc<AtomicUsize>,
    /// The request head of the last request.
    last: Arc<Mutex<String>>,
}

async fn upstream(reply: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Upstream {
    routed(move |authorization, _| reply(authorization)).await
}

async fn routed(reply: impl Fn(&str, &str) -> Reply + Send + Sync + 'static) -> Upstream {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (hits, last) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(String::new())));
    let reply = Arc::new(reply);
    let (counter, sink) = (hits.clone(), last.clone());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let (reply, counter, sink) = (reply.clone(), counter.clone(), sink.clone());
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut reader = BufReader::new(read);
                let (mut head, mut length, mut credential) = (String::new(), 0, String::new());
                let mut path = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    if let Some((name, _)) = lower.split_once(':')
                        && matches!(name, "authorization" | "x-api-key" | "x-goog-api-key")
                    {
                        credential = line[name.len() + 1..].trim().to_owned();
                    }
                    if head.is_empty() {
                        path = line.split(' ').nth(1).unwrap_or_default().to_owned();
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body).await;
                counter.fetch_add(1, Ordering::SeqCst);
                *lock(&sink) = format!("{head}{}", String::from_utf8_lossy(&body));
                let mut answer = reply(&credential, &path);
                if let Reply::Gated(gate, status, body) = answer {
                    gate.notified().await;
                    answer = Reply::Answer(status, body);
                }
                match answer {
                    Reply::Gated(..) => unreachable!(),
                    Reply::Redirect(status, location) => {
                        let out = format!(
                            "HTTP/1.1 {status} X\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = write.write_all(out.as_bytes()).await;
                    }
                    Reply::Answer(status, body) => {
                        let out = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = write.write_all(out.as_bytes()).await;
                    }
                    Reply::Hang => {
                        let _ = write.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n").await;
                        std::future::pending::<()>().await;
                    }
                }
            });
        }
    });
    Upstream { base, hits, last }
}

fn credential(id: &str, token: &str, attributes: &[(&str, &str)]) -> Credential {
    let mut c = crate::credentials::from_document(
        std::path::Path::new("/fixture"),
        std::path::Path::new("/fixture/antigravity.json"),
        serde_json::json!({"type": "antigravity", "access_token": token})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap()
    .unwrap();
    c.id = id.to_owned();
    for (k, v) in attributes {
        c.attributes.insert((*k).to_owned(), (*v).to_owned());
    }
    c
}

/// A manually advanced clock.
fn clock() -> (Capabilities, Arc<Mutex<Instant>>) {
    let now = Arc::new(Mutex::new(Instant::now()));
    let read = now.clone();
    (Capabilities::new(Arc::new(move || *lock(&read))), now)
}

fn advance(now: &Mutex<Instant>, secs: u64) {
    *lock(now) += Duration::from_secs(secs);
}

fn client() -> wreq::Client {
    GoClients::new(Default::default()).get(&Proxy::Inherit)
}

async fn fetch(caps: &Capabilities, credential: &Credential, proxy: &str) -> Option<Arc<ProbedModels>> {
    caps.fetch(
        &client(),
        credential,
        &Config::default(),
        ProbeKey::new(credential, proxy, 0),
    )
    .await
    .ok()
    .map(|(models, _)| models)
}

fn ids(list: &[&str]) -> HashSet<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

const LITE: &str = "gemini-3.1-flash-lite";
const LITE_ANSWER: &str = r#"{"models":{"gemini-3.1-flash-lite":{}},"webSearchModelIds":["gemini-3.1-flash-lite"]}"#;

fn models(available: &[&str], web_search: &[&str]) -> Arc<ProbedModels> {
    Arc::new(ProbedModels {
        provider: "antigravity",
        available: ids(available),
        web_search: ids(web_search),
        ..Default::default()
    })
}

#[test]
fn probe_base_url_uses_attribute_then_metadata_then_daily() {
    let mut c = credential("a", "t", &[]);
    assert_eq!(base_url(&c), BASE_URL_DAILY);
    c.attributes.insert("base_url".into(), " /// ".into());
    assert_eq!(base_url(&c), BASE_URL_DAILY);
    c.metadata.insert("base_url".into(), " http://metadata/ ".into());
    assert_eq!(base_url(&c), "http://metadata");
    c.attributes.insert("base_url".into(), " http://attribute/ ".into());
    assert_eq!(base_url(&c), "http://attribute");
}

#[test]
fn parse_follows_json_unmarshal() {
    let hints = |body: &[u8]| parse(body).map(|answer| answer.web_search);
    assert_eq!(
        hints(br#"{"models":{"gemini-3.1-flash-lite":{}},"webSearchModelIds":[" Gemini-3.1-Flash-Lite ",""]}"#),
        Some(ids(&[LITE]))
    );
    assert_eq!(
        hints(br#"{"models":{"b":{}},"webSearchModelIds":["a"],"WEBSEARCHMODELIDS":["b"]}"#),
        Some(ids(&["b"]))
    );
    assert_eq!(
        hints(br#"{"models":{"a":{}},"webSearchModelIds":["a"],"websearchmodelids":null}"#),
        Some(ids(&[]))
    );
    assert_eq!(
        hints(br#"{"models":{"x":{}},"webSearchModelIds":[null,"x"]}"#),
        Some(ids(&["x"]))
    );
    assert_eq!(hints(br#"{"models":{"x":{}},"other":1}"#), Some(ids(&[])));
    for invalid in [
        &br#"{not-valid-json"#[..],
        br#"{"models":{"x":{}},"webSearchModelIds":[1]}"#,
        br#"{"models":{"x":{}},"webSearchModelIds":"x"}"#,
        br#"["x"]"#,
        br#"{"models":{"x":{}},"webSearchModelIds":[]} x"#,
        br#"{"models":{},"webSearchModelIds":["x"]}"#,
        br#"{"models":[]}"#,
        br#"{"webSearchModelIds":["x"]}"#,
        b"null",
    ] {
        assert_eq!(parse(invalid), None, "{}", String::from_utf8_lossy(invalid));
    }
    assert_eq!(
        parse(br#"{"models":{"x":{"disabled":true}}}"#),
        Some(ProbedModels {
            provider: "antigravity",
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn probe_request_matches_go() {
    let up = upstream(|_| Reply::Answer(200, LITE_ANSWER)).await;
    let (caps, _) = clock();
    let c = credential("ag-req", " ya29.req ", &[("base_url", &format!("{}/", up.base))]);
    assert_eq!(fetch(&caps, &c, "").await, Some(models(&[LITE], &[LITE])));
    let head = lock(&up.last).clone();
    assert!(
        head.starts_with("POST /v1internal:fetchAvailableModels HTTP/1.1\r\n"),
        "{head}"
    );
    for header in [
        "Content-Type: application/json\r\n",
        "Authorization: Bearer ya29.req\r\n",
        "Connection: close\r\n",
        &format!("User-Agent: {}\r\n", crate::antigravity_version::user_agent()),
    ] {
        assert!(head.contains(header), "{header:?} missing: {head}");
    }
    assert!(head.ends_with("\r\n\r\n{}"), "{head}");
    // No token, no probe.
    assert!(
        fetch(&caps, &credential("x", " ", &[("base_url", &up.base)]), "")
            .await
            .is_none()
    );
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_probes_share_one_request() {
    // TestAntigravityCapabilityProbe_DeduplicatesConcurrentRequests.
    let up = upstream(|_| Reply::Answer(200, LITE_ANSWER)).await;
    let (caps, _) = clock();
    let caps = Arc::new(caps);
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let (caps, base) = (caps.clone(), up.base.clone());
        tasks.push(tokio::spawn(async move {
            let c = credential("dedup", "ya29.same", &[("base_url", &base)]);
            fetch(&caps, &c, "").await
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap(), Some(models(&[LITE], &[LITE])));
    }
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn results_are_cached_for_five_minutes_and_failures_for_one() {
    let up =
        upstream(|_| Reply::Answer(200, r#"{"models":{"gemini-3.1-flash-lite":{}},"webSearchModelIds":[]}"#)).await;
    let (caps, now) = clock();
    let c = credential("ttl", "ya29.1", &[("base_url", &up.base)]);
    let answer = Some(models(&[LITE], &[]));
    assert_eq!(fetch(&caps, &c, "").await, answer);
    advance(&now, 299);
    assert_eq!(fetch(&caps, &c, "").await, answer);
    assert_eq!(up.hits.load(Ordering::SeqCst), 1, "served from the cache");
    advance(&now, 1);
    assert_eq!(fetch(&caps, &c, "").await, answer);
    assert_eq!(up.hits.load(Ordering::SeqCst), 2, "expired at 5 minutes");
    assert_eq!(fetch(&caps, &c, "http://p").await, answer);
    assert_eq!(up.hits.load(Ordering::SeqCst), 3, "a different proxy probes again");

    for (status, body) in [(500, ""), (200, "{not-valid-json"), (200, r#"{"models":{}}"#)] {
        let failing = upstream(move |_| Reply::Answer(status, body)).await;
        let (caps, now) = clock();
        let c = credential("fail", "ya29.1", &[("base_url", &failing.base)]);
        assert!(fetch(&caps, &c, "").await.is_none());
        advance(&now, 59);
        assert!(fetch(&caps, &c, "").await.is_none());
        assert_eq!(failing.hits.load(Ordering::SeqCst), 1);
        advance(&now, 1);
        assert!(fetch(&caps, &c, "").await.is_none());
        assert_eq!(failing.hits.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn rejected_tokens_back_off_without_poisoning_the_cache() {
    let up = upstream(|authorization| match authorization {
        "Bearer ya29.bad-token" => Reply::Answer(401, r#"{"error":"unauthorized"}"#),
        "Bearer ya29.forbidden" => Reply::Answer(403, ""),
        _ => Reply::Answer(200, LITE_ANSWER),
    })
    .await;
    let (caps, now) = clock();
    let bad = credential("ag-token", "ya29.bad-token", &[("base_url", &up.base)]);
    let good = credential("ag-token", "ya29.good-token", &[("base_url", &up.base)]);
    assert!(fetch(&caps, &bad, "").await.is_none());
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    assert_eq!(fetch(&caps, &good, "").await, Some(models(&[LITE], &[LITE])));
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    assert!(fetch(&caps, &bad, "").await.is_none());
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);

    let forbidden = credential("ag-token", "ya29.forbidden", &[("base_url", &up.base)]);
    advance(&now, 301);
    assert!(fetch(&caps, &forbidden, "").await.is_none());
    assert_eq!(up.hits.load(Ordering::SeqCst), 3);
    advance(&now, 59);
    assert!(fetch(&caps, &forbidden, "").await.is_none());
    assert_eq!(up.hits.load(Ordering::SeqCst), 3);
    advance(&now, 1);
    assert!(fetch(&caps, &forbidden, "").await.is_none());
    assert_eq!(up.hits.load(Ordering::SeqCst), 4);
}

/// Waits until `count` callers are inside the probe.
async fn in_flight(caps: &Capabilities, count: usize) {
    for _ in 0..500 {
        if caps.in_flight.load(Ordering::SeqCst) >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("callers never joined the probe");
}

#[tokio::test]
async fn a_rejected_probe_does_not_block_a_waiting_token() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = gate.clone();
    let up = upstream(move |authorization| match authorization {
        "Bearer ya29.bad-token" => Reply::Gated(held.clone(), 401, r#"{"error":"unauthorized"}"#),
        _ => Reply::Answer(200, LITE_ANSWER),
    })
    .await;
    let caps = Arc::new(clock().0);
    let bad = credential("ag-concurrent", "ya29.bad-token", &[("base_url", &up.base)]);
    let good = credential("ag-concurrent", "ya29.good-token", &[("base_url", &up.base)]);
    let first = tokio::spawn({
        let caps = caps.clone();
        async move { fetch(&caps, &bad, "").await }
    });
    in_flight(&caps, 1).await;
    let second = tokio::spawn({
        let caps = caps.clone();
        async move { fetch(&caps, &good, "").await }
    });
    in_flight(&caps, 2).await;
    gate.notify_one();
    assert!(first.await.unwrap().is_none());
    assert_eq!(second.await.unwrap(), Some(models(&[LITE], &[LITE])));
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
}

/// A login that one proxy's answer rejected is asked about again through the next proxy.
#[tokio::test]
async fn a_rejection_holds_for_its_own_proxy_only() {
    let up = upstream(|_| Reply::Answer(403, "")).await;
    let caps = clock().0;
    let c = credential("proxy-change", "ya29", &[("base_url", &up.base)]);
    for (proxy, hits) in [("", 1), ("", 1), ("http://p", 2)] {
        assert!(fetch(&caps, &c, proxy).await.is_none());
        assert_eq!(up.hits.load(Ordering::SeqCst), hits, "{proxy}");
    }
}

#[tokio::test]
async fn callers_with_the_rejected_token_share_the_rejection() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let held = gate.clone();
    let up = upstream(move |_| Reply::Gated(held.clone(), 403, "")).await;
    let caps = Arc::new(clock().0);
    let callers: Vec<_> = (0..2)
        .map(|_| credential("same-token", "ya29.shared-bad", &[("base_url", &up.base)]))
        .collect();
    let mut tasks = Vec::new();
    for (i, c) in callers.iter().cloned().enumerate() {
        let task_caps = caps.clone();
        tasks.push(tokio::spawn(async move { fetch(&task_caps, &c, "").await }));
        in_flight(&caps, i + 1).await;
    }
    gate.notify_one();
    for task in tasks {
        assert!(task.await.unwrap().is_none());
    }
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    // Both callers still see the rejection.
    for c in &callers {
        assert!(fetch(&caps, c, "").await.is_none());
    }
    assert_eq!(up.hits.load(Ordering::SeqCst), 1);
    assert_eq!(lock(&caps.failures).len(), 1);
}

#[tokio::test]
async fn probes_follow_redirects() {
    // Go probes with a plain http.Client, which follows a 307 with the same POST.
    let up = routed(|_, path| match path {
        "/v1internal:fetchAvailableModels" => Reply::Redirect(307, "/moved/v1internal:fetchAvailableModels"),
        _ => Reply::Answer(200, LITE_ANSWER),
    })
    .await;
    let caps = clock().0;
    let c = credential("redirect", "ya29", &[("base_url", &up.base)]);
    assert_eq!(fetch(&caps, &c, "").await, Some(models(&[LITE], &[LITE])));
    assert_eq!(up.hits.load(Ordering::SeqCst), 2);
    let head = lock(&up.last).clone();
    assert!(
        head.starts_with("POST /moved/v1internal:fetchAvailableModels "),
        "{head}"
    );
    assert!(head.ends_with("\r\n\r\n{}"), "{head}");
}

/// A manually advanced clock and a short probe timeout.
fn quick() -> Capabilities {
    let mut caps = clock().0;
    caps.timeout = Duration::from_millis(300);
    caps
}

#[tokio::test]
async fn probes_time_out() {
    // TestAntigravityCapabilityProbe_HardTimeout.
    assert_eq!(clock().0.timeout, Duration::from_secs(5));
    let up = upstream(|_| Reply::Hang).await;
    let caps = quick();
    let started = Instant::now();
    let c = credential("hang", "ya29", &[("base_url", &up.base)]);
    assert!(fetch(&caps, &c, "").await.is_none());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= caps.timeout && elapsed < Duration::from_secs(2),
        "{elapsed:?}"
    );
    // A timeout is a transient failure: cached for a minute.
    assert!(matches!(
        caps.cached(&ProbeKey::new(&c, "", 0), caps.now()),
        Some(Err(ProbeError::Timeout | ProbeError::Body))
    ));
}
