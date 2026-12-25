//! Memory gate: the heap a large Claude or Codex request costs on its way through the
//! proxy.
//!
//! A counting global allocator (this test binary only; release builds use the system
//! allocator untouched) records live bytes and allocation calls while one streamed
//! request of about 306 KB, then one of about 1.9 MB, goes from a client through the
//! router to a local fake upstream and back: `/v1/messages` with a Claude login whose
//! `base_url` is a fake Anthropic upstream, then `/v1/responses` through the Codex
//! executor (an API key whose base-url is the fake upstream). The `alloc.count.*` lines
//! are not measured: they are of a local token count, and there is no local tokenizer
//! here. The same Claude bodies then go to a
//! Claude OAuth login through the server's request ids and error log, from a client that
//! is not Claude Code, so they are cloaked, their tools renamed, the CLI identity applied
//! and the body signed: one at a time, then eight at once with the fake upstream holding
//! back its answers, for the heap the eight keep while they wait and the peak their
//! preparation adds. A request is measured only once the heap has stopped moving after
//! the one before it. The request body is built before counting starts and handed to the
//! router directly. The fake upstream runs on its own thread and runtime, which the
//! allocator does not count: hyper sizes its read buffers from how much the previous read
//! returned, so the upstream's allocations depend on scheduling, not on the proxy. Each
//! size is sent three times and gated on the smallest peak and call count. The ceilings
//! are the `alloc.*` lines of `bench/budgets.txt` (a value without a line is reported,
//! not gated); the measured values are printed so a change can update them with a dated
//! note. A line in [`OVER`] is printed and not asserted. Every route runs in one test,
//! one after the other, because the counters are process-wide.
//!
//!   CARGO_PROFILE_TEST_OPT_LEVEL=1 tools/netless.sh cargo test -p ck-server \
//!     --test alloc_budget -- --ignored --nocapture
//!
//! Level 1 is for time alone (about 20 s, two minutes unoptimized): the gated counts and
//! peaks are the same within their run-to-run spread.

#[path = "support/boot.rs"]
mod boot;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::response::IntoResponse;
use ck_server::management::api::{Management, Options};
use futures_util::StreamExt;
use tower::ServiceExt;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static COUNTING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Set on the fake upstream's thread. `const`, so reading it never allocates.
    static UNCOUNTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn counted() -> bool {
    !UNCOUNTED.try_with(std::cell::Cell::get).unwrap_or(false)
}

// SAFETY: every call is forwarded to the system allocator unchanged; the counters are
// plain atomics and never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && counted() {
            grow(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        if counted() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && counted() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            grow(new_size);
        }
        p
    }
}

fn grow(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    if COUNTING.load(Ordering::Relaxed) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The fake upstream drains the request and streams a short reply: Responses events on
/// the Codex path (`/responses`), Claude events otherwise. It only notes whether a Claude
/// request arrived cloaked.
async fn upstream(req: Request) -> axum::response::Response {
    let codex = req.uri().path().ends_with("/responses");
    let mut body = req.into_body().into_data_stream();
    let mut received = Vec::new();
    while let Some(chunk) = body.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    let marker = b"x-anthropic-billing-header";
    CLOAKED.store(received.windows(marker.len()).any(|w| w == marker), Ordering::Relaxed);
    drop(received);
    if codex {
        let sse = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"gpt-5.5\",\"output\":[]}}\n\n\
                   event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}\n\n\
                   event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"ok\"}\n\n\
                   event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\",\"annotations\":[]}]}}\n\n\
                   event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-5.5\",\"output\":[{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n";
        return ([("content-type", "text/event-stream")], sse).into_response();
    }
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n\
               event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
               event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
               event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
               event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
               event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    if HOLD.load(Ordering::Relaxed) {
        // The request is read; answer once the test says so, as a real upstream answers
        // a long prompt only after it has read it.
        WAITING.fetch_add(1, Ordering::Relaxed);
        RELEASE.acquire().await.unwrap().forget();
    }
    ([("content-type", "text/event-stream")], sse).into_response()
}

/// While set, the fake upstream counts each Claude request it has read in `WAITING` and
/// answers it only when `RELEASE` gives it a permit.
static HOLD: AtomicBool = AtomicBool::new(false);
static WAITING: AtomicUsize = AtomicUsize::new(0);
static RELEASE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
/// Whether the last request the fake upstream read carried the cloaking billing block.
static CLOAKED: AtomicBool = AtomicBool::new(false);

/// Waits until the heap holds still: what a request finishes after its response's last
/// byte must not be freed inside the next measurement.
async fn settle() {
    let mut live = LIVE.load(Ordering::Relaxed);
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now = LIVE.load(Ordering::Relaxed);
        if now == live {
            return;
        }
        live = now;
    }
}

/// A coding-agent conversation of about `target` bytes, shaped like `bench/messages`:
/// an 18 KB system prompt, 24 tools, then assistant `tool_use` and user `tool_result`
/// turns.
fn conversation(target: usize) -> Bytes {
    use serde_json::json;
    let filler = |n: usize| "Explain the change in this diff and list any risks. ".repeat(n / 52 + 1);
    let tools: Vec<_> = (0..24)
        .map(|i| {
            json!({
                "name": format!("tool_{i}"),
                "description": filler(400),
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}, "text": {"type": "string"}}},
            })
        })
        .collect();
    let mut messages = vec![json!({"role": "user", "content": filler(2000)})];
    let mut size = 30_000;
    let mut turn = 0;
    while size < target {
        let id = format!("toolu_{turn:06}");
        messages.push(json!({"role": "assistant", "content": [
            {"type": "text", "text": filler(1000)},
            {"type": "tool_use", "id": id, "name": "tool_1", "input": {"path": "src/main.rs"}},
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": filler(20_000)},
        ]}));
        size += 22_000;
        turn += 1;
    }
    let body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "stream": true,
        "system": [{"type": "text", "text": filler(18_000)}],
        "tools": tools,
        "messages": messages,
    });
    Bytes::from(serde_json::to_vec(&body).unwrap())
}

/// [`conversation`] for the cloaked OAuth login (`cloak/` model prefix).
fn cloak_conversation(target: usize) -> Bytes {
    let body = String::from_utf8(conversation(target).to_vec()).unwrap();
    Bytes::from(body.replacen(r#""model":"claude-opus-5-5""#, r#""model":"cloak/claude-opus-5-5""#, 1))
}

/// The same conversation for Codex, in the Responses format: 18 KB of instructions, 24
/// function tools, then reasoning items with encrypted content, function calls and
/// their large outputs.
fn responses_conversation(target: usize) -> Bytes {
    use serde_json::json;
    let filler = |n: usize| "Explain the change in this diff and list any risks. ".repeat(n / 52 + 1);
    let tools: Vec<_> = (0..24)
        .map(|i| {
            json!({
                "type": "function",
                "name": format!("tool_{i}"),
                "description": filler(400),
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}, "text": {"type": "string"}}},
            })
        })
        .collect();
    let mut input =
        vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": filler(2000)}]})];
    let mut size = 30_000;
    let mut turn = 0;
    while size < target {
        let call = format!("call_{turn:06}");
        input.push(json!({"type": "reasoning", "id": format!("rs_{turn:06}"), "summary": [{"type": "summary_text", "text": filler(600)}], "encrypted_content": "gAAAAABo".repeat(150)}));
        input.push(json!({"type": "function_call", "id": format!("fc_{turn:06}"), "call_id": call, "name": "tool_1", "arguments": "{\"path\":\"src/main.rs\"}"}));
        input.push(json!({"type": "function_call_output", "call_id": call, "output": filler(20_000)}));
        size += 22_000;
        turn += 1;
    }
    let body = json!({
        "model": "gpt-5.5",
        "instructions": filler(18_000),
        "input": input,
        "tools": tools,
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "reasoning": {"effort": "medium", "summary": "auto"},
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": "alloc-budget",
    });
    Bytes::from(serde_json::to_vec(&body).unwrap())
}

/// The ceiling for `key` in bench/budgets.txt: `<key> <value> <tolerance %>`, read the way
/// bench/gate.sh reads it. None when the file has no line for it: the value is reported,
/// not gated.
fn budget(key: &str) -> Option<usize> {
    include_str!("../../../bench/budgets.txt")
        .lines()
        .filter_map(|l| l.split('#').next())
        .find_map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            (parts.first() == Some(&key)).then(|| {
                let value: f64 = parts[1].replace('_', "").parse().unwrap();
                let tolerance: f64 = parts.get(2).map_or(0.0, |t| t.parse().unwrap());
                (value * (1.0 + tolerance / 100.0)) as usize
            })
        })
}

/// Budget lines this tree exceeds: printed, not asserted. Remove a line once it is met.
const OVER: &[&str] = &[
    "alloc.306k.allocations",
    "alloc.1900k.allocations",
    "alloc.codex.306k.peak_bytes",
    "alloc.codex.306k.allocations",
    "alloc.codex.1900k.peak_bytes",
    "alloc.codex.1900k.allocations",
    "alloc.cloak.306k.allocations",
    "alloc.cloak.1900k.allocations",
    "alloc.cloak.1900k.c8.held_bytes",
];

/// Prints one measurement beside its ceiling and notes it in `over` when it is above an
/// asserted one.
fn judge(key: &str, value: usize, over: &mut Vec<String>) {
    let Some(max) = budget(key) else {
        // Only the concurrent peak has no line: it depends on scheduling.
        assert!(key.ends_with(".c8.peak_bytes"), "bench/budgets.txt has no {key}");
        println!("{key} {value} (no line: reported, not gated)");
        return;
    };
    let verdict = match (value > max, OVER.contains(&key)) {
        (false, _) => "within",
        (true, true) => "above, not asserted",
        (true, false) => "above",
    };
    println!("{key} {value} ceiling {max}: {verdict}");
    if value > max && !OVER.contains(&key) {
        over.push(format!("{key} {value} > {max}"));
    }
}

/// The fake upstream: its own thread and single-threaded runtime, not counted.
fn start_upstream() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        UNCOUNTED.with(|u| u.set(true));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, Router::new().fallback(upstream)).await.unwrap()
        });
    });
    url
}

/// The two Claude login files, both pointed at the fake upstream. The second is a Claude
/// OAuth login, reached only as `cloak/<model>`: its requests are cloaked (the client is
/// not Claude Code), signed and remapped, as for a coding agent on a subscription. Only the
/// steps for api.anthropic.com itself are skipped.
fn logins(dir: &std::path::Path, upstream_url: &str) -> Vec<ck_provider::credential::Credential> {
    let config = ck_config::Config::parse("{}").unwrap();
    [
        ("claude.json", r#"{"type":"claude","access_token":"tok-A","email":"a@example.com"}"#),
        (
            "claude-oauth.json",
            r#"{"type":"claude","prefix":"cloak","access_token":"sk-ant-oat01-FAKE-alloc-budget","email":"b@example.com","expired":"2099-01-01T00:00:00Z","claude_device_ids":["0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"],"account_uuid":"6f1d2c3b-4a59-4e6f-8a7b-9c0d1e2f3a4b"}"#,
        ),
    ]
    .into_iter()
    .map(|(name, data)| {
        let path = dir.join(name);
        let mut login = ck_provider::credentials::from_file(&config, dir, &path, data.as_bytes())
            .unwrap()
            .unwrap();
        login.attributes.insert("base_url".into(), upstream_url.into());
        login
    })
    .collect()
}

/// The proxy: the API routes alone, and the same behind the request ids and the error log
/// of the served application, which the cloaked login's requests go through.
struct Proxy {
    app: Router,
    logged: Router,
    _booted: boot::Booted,
}

async fn proxy(dir: &std::path::Path) -> Proxy {
    let upstream_url = start_upstream();
    let yaml = format!(
        "access: {{api-keys: [client-key-1]}}\nrouting:\n  force-model-prefix: true\napi-keys:\n  codex:\n  - name: codex-1\n    base-url: {upstream_url}\n    models:\n      - name: gpt-5.5\n    keys:\n      - api-key: sk-FAKE-codex\n"
    );
    let booted = boot::boot(dir, &yaml, logins(dir, &upstream_url)).await;
    let rt = booted.runtime.clone();
    let options = Options {
        log_dir: Some(dir.join("logs")),
        management_password: Some(String::new()),
        update_check_disabled: Some(true),
        ..Default::default()
    };
    let management = Management::with_options(rt.clone(), booted.config_store.clone(), options);
    let app = ck_server::router(rt.clone());
    let logged = ck_server::observability::error_log::router(&management, app.clone());
    Proxy {
        logged: ck_server::observability::api::router(&rt, logged),
        app,
        _booted: booted,
    }
}

/// `route` is "claude" or "cloak" (`/v1/messages`) or "codex" (`/v1/responses`). One request, which must be answered in full.
fn send(proxy: &Proxy, route: &str, body: Bytes) -> impl Future<Output = ()> + Send + 'static {
    let app = if route == "cloak" { &proxy.logged } else { &proxy.app }.clone();
    let (path, done): (_, &'static [u8]) = match route {
        "claude" | "cloak" => ("/v1/messages", b"message_stop"),
        _ => ("/v1/responses", b"response.completed"),
    };
    let request = axum::http::Request::post(path)
        .header("x-api-key", "client-key-1")
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    async move {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let text = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, 200, "{text:?}");
        assert!(text.windows(done.len()).any(|w| w == done), "{text:?}");
    }
}

/// The request body of `route` at about `target` bytes.
fn body_of(route: &str, target: usize) -> Bytes {
    match route {
        "codex" => responses_conversation(target),
        "cloak" => cloak_conversation(target),
        _ => conversation(target),
    }
}

/// The smallest peak and call count of three requests, after one to warm up (connection
/// pool, registries and lazy statics).
async fn measure(proxy: &Proxy, route: &str, body: &Bytes) -> (usize, usize) {
    send(proxy, route, body.clone()).await;
    if route != "codex" {
        assert_eq!(CLOAKED.load(Ordering::Relaxed), route == "cloak", "{route}");
    }
    settle().await;
    let (mut peak, mut calls) = (usize::MAX, usize::MAX);
    for _ in 0..3 {
        let base = LIVE.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        CALLS.store(0, Ordering::Relaxed);
        COUNTING.store(true, Ordering::Relaxed);
        send(proxy, route, body.clone()).await;
        COUNTING.store(false, Ordering::Relaxed);
        peak = peak.min(PEAK.load(Ordering::Relaxed).saturating_sub(base));
        calls = calls.min(CALLS.load(Ordering::Relaxed));
        settle().await;
    }
    (peak, calls)
}

/// `CONCURRENT` cloaked requests at once, each waiting for the fake upstream's answer, as a
/// coding agent's requests wait seconds for the first token of a long prompt. Returns
/// `held`, the heap they keep between them while they wait, every one prepared and sent,
/// and `peak`, which adds what their preparations overlapped and depends on scheduling.
async fn concurrent(proxy: &Proxy, body: &Bytes) -> (usize, usize) {
    HOLD.store(true, Ordering::Relaxed);
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    COUNTING.store(true, Ordering::Relaxed);
    let tasks: Vec<_> = (0..CONCURRENT)
        .map(|_| tokio::spawn(send(proxy, "cloak", body.clone())))
        .collect();
    // A request that fails before it reaches the upstream ends its task early: stop
    // waiting then, release the others and let its panic report why.
    let deadline = Instant::now() + Duration::from_secs(120);
    while WAITING.load(Ordering::Relaxed) < CONCURRENT
        && !tasks.iter().any(|task| task.is_finished())
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let waiting = WAITING.load(Ordering::Relaxed);
    let held = LIVE.load(Ordering::Relaxed).saturating_sub(base);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    COUNTING.store(false, Ordering::Relaxed);
    RELEASE.add_permits(CONCURRENT);
    let aborts: Vec<_> = tasks.iter().map(|task| task.abort_handle()).collect();
    match tokio::time::timeout(Duration::from_secs(120), futures_util::future::join_all(tasks)).await {
        Ok(results) => results.into_iter().for_each(|result| result.unwrap()),
        Err(_) => {
            aborts.iter().for_each(tokio::task::AbortHandle::abort);
            panic!("requests still running 120 s after the fake upstream answered");
        }
    }
    HOLD.store(false, Ordering::Relaxed);
    assert_eq!(waiting, CONCURRENT, "requests that reached the fake upstream");
    (held, peak)
}

const CONCURRENT: usize = 8;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "heap budgets are not a gate yet (REQUIREMENTS.md, \"Numbers: Request heap budgets\"); run with --ignored"]
async fn large_requests_stay_within_their_heap_budget() {
    let dir = tempfile::tempdir().unwrap();
    let proxy = proxy(dir.path()).await;
    let mut over = Vec::new();
    for (route, name, target) in [
        ("claude", "306k", 306_000),
        ("claude", "1900k", 1_900_000),
        ("codex", "codex.306k", 306_000),
        ("codex", "codex.1900k", 1_900_000),
        ("cloak", "cloak.306k", 306_000),
        ("cloak", "cloak.1900k", 1_900_000),
    ] {
        let body = body_of(route, target);
        let (peak, calls) = measure(&proxy, route, &body).await;
        println!(
            "{name}: body {} B, peak live {peak} B ({:.1}x body), {calls} allocations",
            body.len(),
            peak as f64 / body.len() as f64,
        );
        judge(&format!("alloc.{name}.peak_bytes"), peak, &mut over);
        judge(&format!("alloc.{name}.allocations"), calls, &mut over);
    }

    let body = cloak_conversation(1_900_000);
    let (held, peak) = concurrent(&proxy, &body).await;
    println!("cloak.1900k x{CONCURRENT} waiting: body {} B each", body.len());
    judge(&format!("alloc.cloak.1900k.c{CONCURRENT}.held_bytes"), held, &mut over);
    judge(&format!("alloc.cloak.1900k.c{CONCURRENT}.peak_bytes"), peak, &mut over);
    assert!(over.is_empty(), "over budget (bench/budgets.txt): {over:?}");
}
