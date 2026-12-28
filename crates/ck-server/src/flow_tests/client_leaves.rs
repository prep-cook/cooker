//! An HTTP client that leaves: its upstream request ends at once, or for a key with a quota once its
//! usage is known, unless the request asked to run without it.

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};

use super::chat_rejection::configured_quota_runtime;
use super::*;
use crate::observability::usage_costs::Group;
use crate::testing::Counts;

const WAIT: Duration = Duration::from_secs(10);
const SECOND: Duration = Duration::from_secs(1);
/// A key with a quota of 100 tokens, and one without a quota.
pub(super) const METERED: &str = "demo-key";
pub(super) const PLAIN: &str = "plain-key";

/// A client protocol and the upstream that answers it.
struct Case {
    path: fn(bool) -> &'static str,
    /// The body without its `stream` member.
    body: &'static str,
    entry: &'static str,
    /// The first events of a streamed answer: content `hi`, and `reported` tokens.
    opening: &'static str,
    reported: u64,
    /// The events that complete the answer, and the tokens they report.
    ending: &'static str,
    total: u64,
}

const CHAT: Case = Case {
    path: |_| "/v1/chat/completions",
    body: r#"{"model":"fast","messages":[{"role":"user","content":"hello"}]}"#,
    entry: "openai-compatibility:\n    - {name: up-a, base-url: 'BASE/v1', keys: [{api-key: key-a}], models: [{name: up-model, alias: fast}]}\n",
    opening: "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}\n\n",
    reported: 4,
    ending: "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7}}\n\ndata: [DONE]\n\n",
    total: 7,
};

const RESPONSES: Case = Case {
    path: |_| "/v1/responses",
    body: r#"{"model":"fast","input":"hello"}"#,
    entry: "codex:\n    - {name: up-a, base-url: 'BASE/v1', keys: [{api-key: key-a}], models: [{name: gpt-5.4, alias: fast}]}\n",
    opening: concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"up_1\",\"object\":\"response\",\"created_at\":1,\"model\":\"gpt-5.4\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
        "event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"up_1\",\"object\":\"response\",\"created_at\":1,\"model\":\"gpt-5.4\",\"status\":\"in_progress\",\"output\":[],\"usage\":{\"input_tokens\":7,\"output_tokens\":1,\"total_tokens\":8}}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}\n\n",
        "event: response.content_part.added\ndata: {\"type\":\"response.content_part.added\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi\"}\n\n",
    ),
    reported: 8,
    ending: concat!(
        "event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"text\":\"hi\"}\n\n",
        "event: response.content_part.done\ndata: {\"type\":\"response.content_part.done\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"hi\"}}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"up_1\",\"object\":\"response\",\"created_at\":1,\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"msg_1\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":7,\"output_tokens\":2,\"total_tokens\":9}}}\n\n",
    ),
    total: 9,
};

const MESSAGES: Case = Case {
    path: |_| "/v1/messages",
    body: r#"{"model":"fast","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}"#,
    entry: "claude:\n    - {name: up-a, base-url: 'BASE', keys: [{api-key: key-a}], models: [{name: claude-sonnet-4-5-20250929, alias: fast}]}\n",
    opening: concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
    ),
    reported: 8,
    ending: "",
    total: 0,
};

const GEMINI: Case = Case {
    path: |stream| {
        if stream {
            "/v1beta/models/fast:streamGenerateContent?alt=sse"
        } else {
            "/v1beta/models/fast:generateContent"
        }
    },
    body: r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
    entry: "gemini:\n    - {name: up-a, base-url: 'BASE', keys: [{api-key: key-a}], models: [{name: gemini-2.5-flash, alias: fast}]}\n",
    // The client gets an event once the next one arrived.
    opening: concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]},\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":1,\"totalTokenCount\":8},\"modelVersion\":\"gemini-2.5-flash\",\"responseId\":\"r1\"}\n\n",
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]},\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":1,\"totalTokenCount\":8},\"modelVersion\":\"gemini-2.5-flash\",\"responseId\":\"r1\"}\n\n",
    ),
    reported: 8,
    ending: "",
    total: 0,
};

/// An upstream that begins its answer, or holds it back, and then waits for the test or for its
/// connection to close.
pub(super) struct Held {
    pub(super) base: String,
    /// Whether each request got a streamed answer, once its answer began.
    asked: mpsc::UnboundedReceiver<bool>,
    /// When the gateway closed a connection; the upstream never closes one itself.
    closed: mpsc::UnboundedReceiver<std::time::Instant>,
    pub(super) finish: Arc<Notify>,
}

/// Without an `opening` the `ending` is a whole HTTP answer.
async fn held(opening: Option<&'static str>, ending: &'static str) -> Held {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (asks, asked) = mpsc::unbounded_channel();
    let (closes, closed) = mpsc::unbounded_channel();
    let finish = Arc::new(Notify::new());
    let release = finish.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (asks, closes, release) = (asks.clone(), closes.clone(), release.clone());
            tokio::spawn(async move {
                let request = read_request(&mut stream).await;
                let streamed = request.contains(r#""stream":true"#) || request.contains(":streamGenerateContent");
                if let Some(opening) = opening {
                    let (kind, opening) = match streamed {
                        true => ("text/event-stream", opening),
                        false => ("application/json", "{"),
                    };
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n");
                    stream.write_all(format!("{head}{opening}").as_bytes()).await.unwrap();
                }
                asks.send(streamed).unwrap();
                let mut byte = [0; 1];
                tokio::select! {
                    _ = stream.read(&mut byte) => {}
                    () = release.notified() => {
                        stream.write_all(ending.as_bytes()).await.unwrap();
                        let _ = stream.read(&mut byte).await;
                    }
                }
                let _ = closes.send(std::time::Instant::now());
            });
        }
    });
    Held {
        base,
        asked,
        closed,
        finish,
    }
}

pub(super) async fn hold_responses_reply() -> Held {
    held(Some(RESPONSES.opening), RESPONSES.ending).await
}

pub(super) async fn read_request(stream: &mut TcpStream) -> String {
    let mut seen = Vec::new();
    loop {
        assert_ne!(stream.read_buf(&mut seen).await.unwrap(), 0);
        let text = String::from_utf8_lossy(&seen);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = head
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ")?.parse().ok())
            .unwrap_or(0);
        if body.len() >= length {
            return text.into_owned();
        }
    }
}

struct Service {
    _dir: tempfile::TempDir,
    counts: Arc<Counts>,
    writer: ck_quota::Writer,
    rt: Arc<Runtime>,
    addr: std::net::SocketAddr,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    /// The quota's revision before the request; each charge advances it by one.
    revision: u64,
}

#[path = "client_leaves/usd.rs"]
mod usd;

async fn service(case: &Case, upstream: &Held) -> Service {
    let entries = format!(
        "observability: {{usage: {{usage-statistics-enabled: true}}}}\napi-keys:\n  {}",
        case.entry.replace("BASE", &upstream.base)
    );
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    rt.usage_queue().configure(true, &rt.config());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::observability::api::router(&rt, crate::routes::router(rt.clone()));
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    Service {
        _dir: dir,
        counts,
        writer,
        revision: rt.control.quota().revisions().live,
        rt,
        addr,
        server,
    }
}

impl Service {
    async fn send(&self, key: &str, path: &str, header: &str, body: &str) -> TcpStream {
        let mut client = TcpStream::connect(self.addr).await.unwrap();
        let head = head(body).replacen("/v1/chat/completions", path, 1).replacen(
            "host: x\r\n",
            &format!("host: x\r\nauthorization: Bearer {key}\r\n{header}"),
            1,
        );
        client.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
        client
    }

    /// Waits for the attempt to end. Its only usage record, the credential's results and the tokens
    /// charged.
    async fn ended(self, label: &str) -> (serde_json::Value, Vec<Selected>, u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.rt.tasks.is_empty() || self.rt.control.request_ids().live() != 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{label}: the attempt never ended"));
        assert_eq!(self.rt.store.stats().failure, 0, "{label}");
        let records = self.rt.usage_queue().pop_oldest(10);
        assert_eq!(records.len(), 1, "{label}");
        let record: serde_json::Value = serde_json::from_slice(&records[0]).unwrap();
        let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
        let costs = self.rt.costs.report(days, Group::ClientKey);
        let counted: u64 = costs.values().map(|row| row.input_tokens + row.output_tokens).sum();
        let reported = record["tokens"]["total_tokens"].as_u64();
        assert_eq!(reported.unwrap_or(0), counted, "{label}: with or without a limit");
        let outcomes = OWNER_RESULTS.with_borrow(|probe| {
            let results = probe.as_ref().unwrap();
            results.iter().map(|(_, outcome)| outcome.clone()).collect()
        });
        self.server.abort();
        let charges = self.rt.control.quota().revisions().live - self.revision;
        self.writer.shutdown().await.unwrap();
        let charged = self.counts.used("key-2");
        assert_eq!(charges, u64::from(charged > 0), "{label}: charged once");
        (record, outcomes, charged)
    }
}

fn streaming(body: &str, stream: bool) -> String {
    match stream {
        true => format!(r#"{},"stream":true}}"#, body.strip_suffix('}').unwrap()),
        false => body.to_owned(),
    }
}

pub(super) async fn read_until(client: &mut TcpStream, text: &str) {
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains(text) {
        let read = tokio::time::timeout(WAIT, client.read_buf(&mut seen)).await;
        let read = read.map_or(0, Result::unwrap);
        assert_ne!(read, 0, "no {text} in {}", String::from_utf8_lossy(&seen));
    }
}

pub(super) fn assert_client_left(label: &str, record: &serde_json::Value, outcomes: &[Selected], tokens: u64) {
    let recorded = record["tokens"]["total_tokens"].as_u64();
    assert_eq!(recorded.unwrap_or(0), tokens, "{label}: {record}");
    assert_eq!(record["failed"], true, "{label}: {record}");
    assert_eq!(
        record["fail"],
        serde_json::json!({"status_code": 499, "body": "stream.cancelled"}),
        "{label}"
    );
    assert!(
        outcomes.iter().all(|o| *o == Selected::Cancelled),
        "{label}: {outcomes:?}"
    );
}

/// The client of a key without a quota leaves `begun` requests in the middle of the answer, others
/// before its head.
async fn leaves(name: &str, case: &Case, stream: bool, begun: bool) {
    let label = format!("{name}, stream {stream}, begun {begun}");
    let mut upstream = held(begun.then_some(case.opening), "").await;
    let service = service(case, &upstream).await;
    let mut client = service
        .send(PLAIN, (case.path)(stream), "", &streaming(case.body, stream))
        .await;
    let streamed = tokio::time::timeout(WAIT, upstream.asked.recv())
        .await
        .unwrap()
        .unwrap();
    if stream && begun {
        read_until(&mut client, "hi").await;
    } else {
        // Nothing reaches the client: the opening gets the time to be read.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        upstream.closed.try_recv().is_err(),
        "{label}: closed before the client left"
    );
    let left = std::time::Instant::now();
    drop(client);
    let closed = tokio::time::timeout(Duration::from_secs(1), upstream.closed.recv()).await;
    let closed = closed
        .unwrap_or_else(|_| panic!("{label}: the upstream runs on"))
        .unwrap();
    assert!(closed - left < Duration::from_secs(1), "{label}");

    let (record, outcomes, charged) = service.ended(&label).await;
    let reported = if begun && streamed { case.reported } else { 0 };
    assert_eq!(charged, 0, "{label}");
    assert_client_left(&label, &record, &outcomes, reported);
    assert!(upstream.asked.try_recv().is_err(), "{label}: sent again");
}

#[tokio::test]
async fn a_client_that_leaves_ends_its_upstream_request() {
    for (name, case) in [
        ("chat", CHAT),
        ("responses", RESPONSES),
        ("messages", MESSAGES),
        ("gemini", GEMINI),
    ] {
        for stream in [true, false] {
            for begun in [true, false] {
                leaves(name, &case, stream, begun).await;
            }
        }
    }
}

/// What follows once a client of a key with a quota left.
#[derive(Clone, Copy)]
enum Then {
    Nothing,
    /// The upstream ends its answer this long after the client left.
    Ends(Duration),
    /// The gateway shuts down one second later, with this limit for the responses in progress.
    Shutdown(Duration),
}

/// How a departed metered client's request ended.
struct Read {
    /// How long the upstream stayed open without the client.
    open: Duration,
    charged: u64,
    /// Whether the account's lease was still held after the client left.
    leased: bool,
    /// Whether the gateway asked upstream for a streamed answer.
    streamed: bool,
}

/// The client of a key with a quota leaves, in the middle of the answer if it has `begun`. The
/// clock is paused from before that on.
async fn metered(label: &str, case: &Case, stream: bool, begun: bool, then: Then) -> Read {
    let mut upstream = held(begun.then_some(case.opening), case.ending).await;
    let service = service(case, &upstream).await;
    let mut client = service
        .send(METERED, (case.path)(stream), "", &streaming(case.body, stream))
        .await;
    let asked = tokio::time::timeout(WAIT, upstream.asked.recv()).await;
    let streamed = asked.unwrap().unwrap();
    if stream && begun {
        read_until(&mut client, "hi").await;
    }
    tokio::time::pause();
    // The paused clock advances once every task waits: the gateway has read what upstream sent.
    tokio::time::sleep(SECOND).await;
    let left = tokio::time::Instant::now();
    drop(client);
    tokio::time::sleep(SECOND / 2).await;
    let leased = OWNER_RESULTS.with_borrow(|probe| probe.as_ref().unwrap().is_empty());
    match then {
        Then::Nothing => {}
        Then::Ends(after) => {
            let finish = upstream.finish.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(left + after).await;
                finish.notify_one();
            });
        }
        Then::Shutdown(limit) => {
            tokio::time::sleep_until(left + SECOND).await;
            service.rt.cut_responses_after(limit);
            service.rt.begin_shutdown();
        }
    }
    let closed = tokio::time::timeout(90 * SECOND, upstream.closed.recv()).await;
    assert!(closed.is_ok(), "{label}: the upstream runs on");
    let open = left.elapsed();
    let (record, outcomes, charged) = service.ended(label).await;
    assert_client_left(label, &record, &outcomes, charged);
    assert!(upstream.asked.try_recv().is_err(), "{label}: sent again");
    tokio::time::resume();
    Read {
        open,
        charged,
        leased,
        streamed,
    }
}

/// The usage arrives within the thirty seconds: it is charged, and the upstream, which keeps its
/// connection open, is not read any longer.
#[tokio::test]
async fn a_departed_metered_client_is_charged_the_usage_reported_after_it_left() {
    let whole = Case {
        ending: concat!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 228\r\n\r\n",
            r#"{"id":"c","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#,
        ),
        ..CHAT
    };
    for (name, case, begun) in [
        ("chat", CHAT, true),
        ("responses", RESPONSES, true),
        ("chat before its head", whole, false),
    ] {
        let read = metered(name, &case, begun, begun, Then::Ends(20 * SECOND)).await;
        assert_eq!(read.charged, case.total, "{name}");
        assert!(
            (20 * SECOND..21 * SECOND).contains(&read.open),
            "{name}: {:?}",
            read.open
        );
    }
}

/// An upstream that refuses the request after the client left is no failure of the account.
#[tokio::test]
async fn a_refusal_after_a_metered_client_left_is_recorded_as_its_leaving() {
    let refused = Case {
        ending: "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}",
        ..CHAT
    };
    let read = metered("refused", &refused, true, false, Then::Ends(SECOND)).await;
    assert_eq!(read.charged, 0);
}

/// The answer never ends: the upstream is cut after thirty seconds and its last report is charged.
#[tokio::test]
async fn a_departed_metered_client_is_read_for_thirty_seconds() {
    for (name, case) in [
        ("chat", CHAT),
        ("responses", RESPONSES),
        ("messages", MESSAGES),
        ("gemini", GEMINI),
    ] {
        for (stream, begun) in [(true, true), (false, true), (true, false)] {
            let label = format!("{name}, stream {stream}, begun {begun}");
            let read = metered(&label, &case, stream, begun, Then::Nothing).await;
            let reported = if begun && read.streamed { case.reported } else { 0 };
            assert_eq!(read.charged, reported, "{label}");
            assert!(read.leased, "{label}: the lease goes with its client");
            assert!(
                (29 * SECOND..31 * SECOND).contains(&read.open),
                "{label}: {:?}",
                read.open
            );
        }
    }
}

/// The last usage and the end of the thirty seconds meet: one of the two reports is charged, once.
#[tokio::test]
async fn a_departed_metered_client_is_charged_once_at_the_limit() {
    let step = Duration::from_millis(20);
    for (after, expected) in [
        (30 * SECOND - step, &[CHAT.total][..]),
        (30 * SECOND, &[CHAT.reported, CHAT.total]),
        (30 * SECOND + step, &[CHAT.reported]),
    ] {
        let label = format!("usage after {after:?}");
        let read = metered(&label, &CHAT, true, true, Then::Ends(after)).await;
        assert!(expected.contains(&read.charged), "{label}: {}", read.charged);
    }
}

/// A shutdown's limit cuts the answer before the thirty seconds end; a request that upstream has
/// not answered ends as the shutdown starts.
#[tokio::test]
async fn a_shutdown_ends_the_wait_for_a_departed_metered_client() {
    for (begun, reported, ends) in [(true, CHAT.reported, 11 * SECOND), (false, 0, SECOND)] {
        let label = format!("shutdown, begun {begun}");
        let read = metered(&label, &CHAT, true, begun, Then::Shutdown(10 * SECOND)).await;
        assert_eq!(read.charged, reported, "{label}");
        assert!((ends..ends + SECOND).contains(&read.open), "{label}: {:?}", read.open);
    }
}

/// A request that asked for a resumable stream, and a background response, run to their end.
#[tokio::test]
async fn a_request_that_runs_without_its_client_is_finished_and_charged() {
    let background = r#"{"model":"fast","input":"hello","background":true}"#;
    for (name, case, header, body) in [
        ("resumable", CHAT, "x-ck-stream-cursor: v1.e.0\r\n", CHAT.body),
        ("background", RESPONSES, "", background),
    ] {
        let mut upstream = held(Some(case.opening), case.ending).await;
        let service = service(&case, &upstream).await;
        let mut client = service
            .send(METERED, (case.path)(true), header, &streaming(body, true))
            .await;
        read_until(&mut client, "hi").await;
        drop(client);
        let closed = tokio::time::timeout(Duration::from_millis(500), upstream.closed.recv()).await;
        assert!(closed.is_err(), "{name}: cut when its client left");
        upstream.finish.notify_one();

        let (record, outcomes, charged) = service.ended(name).await;
        assert_eq!(charged, case.total, "{name}");
        assert_eq!(record["failed"], false, "{name}: {record}");
        assert_eq!(outcomes, [Selected::Success], "{name}");
    }
}

/// No second round follows for a client that left while its request waited for one.
#[tokio::test]
async fn a_client_that_leaves_between_two_rounds_ends_the_request() {
    for leaves in [false, true] {
        let refusal = || stream_upstream::Reply::status(503, "application/json", BOOM);
        let upstream = stream_upstream::StreamUpstream::start([refusal(), refusal()]).await;
        let text = format!(
            "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\nrouting:\n  retry: {{request-retry: 1, max-retry-interval: 30}}\n  cooldown: {{transient-error-cooldown-seconds: 1}}\n",
            upstream.url()
        );
        let (rt, addr, server) = serving(&text).await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(WAIT, upstream.delivered(0)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        if leaves {
            drop(client);
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(upstream.requests(), 1);
        } else {
            status_line(&mut client).await;
            assert_eq!(upstream.requests(), 2, "the request waits for its second round");
        }
        assert_eq!(rt.control.request_ids().live(), 0);
        server.abort();
    }
}

/// A client that leaves while its model router asks the judge ends the judge's request too.
#[tokio::test]
async fn a_client_that_leaves_ends_its_judge() {
    let mut judge = held(None, "").await;
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("benchmarks.json");
    let rows = [("cheap", 30, 0.1), ("top", 70, 3.0)].map(|(name, index, cost)| {
        serde_json::json!({"name": name, "evaluations": {"artificial_analysis_intelligence_index": index},
            "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": cost}}})
    });
    std::fs::write(&cache, serde_json::json!({"fetchedAt": 0, "data": rows}).to_string()).unwrap();
    let text = format!(
        "artificial-analysis: {{cache-file: '{}'}}\napi-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{base}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-grade, alias: grade}}, {{name: up-cheap, alias: cheap}}, {{name: up-top, alias: top}}]}}\nmodel-routers:\n  - {{name: smart, judge: grade, models: [cheap, top]}}\n",
        cache.display(),
        base = judge.base,
    );
    let (rt, addr, server) = serving(&text).await;
    let body = BODY.replace("up-model", "smart");
    let mut client = TcpStream::connect(addr).await.unwrap();
    client
        .write_all(format!("{}{body}", head(&body)).as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(WAIT, judge.asked.recv()).await.unwrap().unwrap();
    drop(client);
    let closed = tokio::time::timeout(Duration::from_secs(1), judge.closed.recv()).await;
    assert!(closed.is_ok(), "the judge runs on");
    assert!(judge.asked.try_recv().is_err(), "sent again");
    tokio::time::timeout(WAIT, async {
        while !rt.tasks.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[path = "client_leaves/idle.rs"]
mod idle;
