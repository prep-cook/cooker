//! The Antigravity executor through the pipeline against a local upstream, checked against
//! CLIProxyAPI's recorded behaviour (`tests/fixtures/antigravity_go.json`, owner rulings
//! 68-70): the upstream request each client protocol makes, the refusal each failure
//! returns, the usage the canonical stream accounts, and the signatures and text each
//! client receives.

mod support;

use ck_config::Config;
use ck_provider::Executors;
use ck_provider::antigravity_credits as credits;
use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, RequestIngress, ResponseEgress};
use ck_provider::credential::Credential;
use ck_provider::exec::{ExecError, UsageObserver, UsageSink};
use ck_provider::pipeline::Started;
use ck_stream::{Read, ScratchLease, Terminal, Writer};
use ck_translate::anthropic;
use ck_translate::gemini;
use ck_translate::responses;
use serde_json::Value;
use support::upstream::{Captured, Reply, StreamUpstream};
use support::{Exchange, Published, Streams, identity};

#[path = "exec_antigravity/recorded_exchanges.rs"]
mod recorded_exchanges;
#[path = "exec_antigravity/signatures.rs"]
mod signatures;
#[path = "exec_antigravity/translation.rs"]
mod translation;
use recorded_exchanges::scenario;

const LIMIT: u64 = 1 << 20;

/// The client protocol a recorded scenario's `source` names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Client {
    Chat,
    Anthropic,
    Responses,
    Gemini,
}

impl Client {
    fn of(source: &str) -> Self {
        match source {
            "openai" => Self::Chat,
            "claude" => Self::Anthropic,
            "openai-response" => Self::Responses,
            "gemini" => Self::Gemini,
            other => panic!("no client codec for {other}"),
        }
    }
}

/// The scenario's credential, its `UPSTREAM` placeholders pointing at `addr`.
fn credential(s: &Value, addr: &str) -> Credential {
    let place = |v: &Value| match v {
        Value::String(text) => Value::String(text.replace("UPSTREAM", addr)),
        other => other.clone(),
    };
    let metadata = s["metadata"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), place(v)))
        .collect();
    let dir = std::path::Path::new("/fixture");
    let mut credential = Credential::from_file(dir, &dir.join("antigravity.json"), metadata).unwrap();
    credential.id = s["auth_id"].as_str().unwrap().to_owned();
    for (k, v) in s["attributes"].as_object().into_iter().flatten() {
        credential
            .attributes
            .insert(k.clone(), v.as_str().unwrap().replace("UPSTREAM", addr));
    }
    if s["known_credits"] == true {
        let known = credits::Hint {
            known: true,
            available: true,
            ..credits::Hint::default()
        };
        credits::set_hint(&credential.id, known);
    }
    if s["credits"] == true {
        credential = credits::request_on(&credential);
    }
    credential
}

fn reply(s: &Value) -> Reply {
    let upstream = &s["upstream"];
    let content_type = upstream["headers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|h| h[0].as_str().unwrap().eq_ignore_ascii_case("content-type"))
        .map_or("application/json", |h| h[1].as_str().unwrap());
    let status = upstream["status"].as_u64().unwrap() as u16;
    let body = upstream["body"].as_str().unwrap();
    let reply = Reply::status(status, content_type, body.to_owned());
    // `missing`: the upstream promised that many more bytes and closed the connection.
    match upstream["missing"].as_u64() {
        Some(missing) => reply.short_by(missing as usize),
        None => reply,
    }
}

/// What one recorded exchange produced.
struct Run {
    started: Result<Started, ExecError>,
    client: Client,
    operation: Operation,
    streaming: bool,
    captured: Vec<Captured>,
    _request: Writer,
    /// Kept until the producer has read the answer.
    _upstream: Option<StreamUpstream>,
}

/// Sends the scenario's client request through the selector's Antigravity arm.
async fn run(streams: &Streams, s: &Value) -> Run {
    run_with(streams, s, UsageSink::default()).await
}

/// `run`, with `usage` as the attempt's usage sink.
async fn run_with(streams: &Streams, s: &Value, usage: UsageSink) -> Run {
    let upstream = StreamUpstream::start([reply(s)]).await;
    let run = run_on(streams, s, &upstream, usage).await;
    Run {
        captured: upstream.captured(),
        _upstream: Some(upstream),
        ..run
    }
}

fn scenario_request(
    s: &Value,
    upstream: &StreamUpstream,
    usage: UsageSink,
    client: Client,
) -> (Exchange, Vec<u8>, Operation, bool) {
    let compact = s["alt"] == "responses/compact";
    let operation = match s["op"].as_str().unwrap() {
        "count" => Operation::CountTokens,
        _ if compact => Operation::Compact,
        _ => Operation::Generate,
    };
    let model = s["model"].as_str().unwrap();
    let addr = upstream.url();
    let addr = addr.trim_start_matches("http://");
    let mut exchange = Exchange::new(credential(s, addr), model, "/client");
    if s["resolve_model"] == true {
        let catalog = ck_provider::registry::pinned();
        let models = catalog.channel("antigravity");
        let info = models.iter().find(|m| m.id == model).unwrap().clone();
        exchange.resolved_model = Some(ck_provider::exec::ResolvedModel {
            info,
            source: ck_provider::exec::ResolvedSource::Registered,
        });
    }
    exchange.cfg = Config::parse(s["config"].as_str().unwrap_or_default()).unwrap();
    exchange.usage = usage;
    for (k, v) in s["headers"].as_object().into_iter().flatten() {
        exchange.headers.insert(
            http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.as_str().unwrap().parse().unwrap(),
        );
    }
    let mut body: Value = serde_json::from_str(s["payload"].as_str().unwrap()).unwrap();
    // The operation, not the body, picks CLIProxyAPI's unstreamed compact; the compact route
    // takes no `stream`.
    if compact {
        body.as_object_mut().unwrap().remove("stream");
    }
    let body = serde_json::to_vec(&body).unwrap();
    // A Gemini client states streaming in its route's action.
    let streaming = s["op"] == "stream";
    if client == Client::Gemini {
        exchange.streaming = Some(streaming);
    }
    if !compact {
        exchange.alt = s["alt"].as_str().filter(|a| !a.is_empty()).map(str::to_owned);
    }
    exchange.derived_session = s["derived_session"].as_str().map(str::to_owned);
    (exchange, body, operation, streaming)
}

async fn run_on(streams: &Streams, s: &Value, upstream: &StreamUpstream, usage: UsageSink) -> Run {
    let client = Client::of(s["source"].as_str().unwrap());
    let (exchange, body, operation, streaming) = scenario_request(s, upstream, usage, client);
    let model = exchange.model.as_str();
    let (store, id) = (&streams.store, identity(Direction::Request));
    let mut writer = streams.request();
    let response = streams.response(&writer);
    let readers = streams.readers(response.id());
    let executors = Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    let attempt = exchange.attempt();
    assert_eq!(executors.destination(&attempt), Some("antigravity"));
    macro_rules! start {
        ($ingress:expr) => {{
            let mut ingress = $ingress.unwrap();
            ingress.advance(&mut writer, &body).unwrap();
            let validated = ingress
                .finish(&mut writer, &ck_provider::codec::ClientCapability)
                .and_then(|fenced| executors.refence(&attempt, fenced.view()))
                .expect("the fence accepts");
            let validated = executors
                .refence(&attempt, validated.view())
                .expect("the re-fence accepts");
            let mut request = exchange.request(validated);
            executors
                .start(&attempt, &mut request, &mut writer, response, readers)
                .await
        }};
    }
    let started = match client {
        Client::Chat => start!(ck_translate::chat::request::Ingress::new(
            &mut writer,
            store,
            id,
            operation,
            LIMIT
        )),
        Client::Anthropic => start!(anthropic::request::Ingress::new(
            &mut writer,
            store,
            id,
            operation,
            LIMIT
        )),
        Client::Responses => start!(responses::request::Ingress::new(
            &mut writer,
            store,
            id,
            operation,
            LIMIT
        )),
        Client::Gemini => start!(gemini::request::Ingress::new(
            &mut writer,
            store,
            id,
            operation,
            model,
            LIMIT
        )),
    };
    Run {
        started,
        client,
        operation,
        streaming,
        captured: Vec::new(),
        _request: writer,
        _upstream: None,
    }
}

async fn produce(streams: &Streams, started: Started) -> (Result<(), ExecError>, Published, Writer) {
    let published = streams.read_to_end(started.stream.id()).await;
    let outcome = started.producer.await.expect("the producer does not panic");
    (outcome, published, started.stream)
}

/// The last canonical usage snapshot the response stream holds, if any.
fn usage(published: &Published) -> Option<Value> {
    let record = published
        .records
        .iter()
        .rev()
        .map(|r| String::from_utf8_lossy(r).into_owned())
        .find(|r| r.lines().any(|l| l == "event: x_ck.usage"))?;
    let data = record.lines().find_map(|l| l.strip_prefix("data: "))?;
    let data: Value = serde_json::from_str(data).unwrap();
    Some(data["usage"].clone())
}

/// Checks the canonical snapshot against the usage CLIProxyAPI recorded. CLIProxyAPI counts
/// output without reasoning; the canonical output includes it. A reasoning count and a total
/// are compared where the client protocol reports one.
fn lease_bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(lease.len());
    while bytes.len() < lease.len() {
        bytes.extend_from_slice(lease.chunk(bytes.len()).unwrap());
    }
    bytes
}

fn deliver(streams: &Streams, owner: &mut Writer, egress: &mut impl ResponseEgress) -> String {
    let mut reader = streams.reader(owner.id());
    let mut out = Vec::new();
    while let std::task::Poll::Ready(Some(read)) = reader.try_next() {
        match read {
            Read::Record(lease) => egress
                .advance(owner, lease, |bytes| {
                    out.extend_from_slice(&lease_bytes(&bytes));
                    Ok(())
                })
                .expect("the client egress accepts the record"),
            Read::Terminal(terminal) => assert_eq!(terminal, Terminal::Done),
        }
    }
    egress.finish().expect("the client egress finishes");
    String::from_utf8(out).unwrap()
}

/// What the client's own egress writes from the response stream.
fn delivered(streams: &Streams, owner: &mut Writer, client: Client, op: Operation, streaming: bool) -> String {
    let id = identity(Direction::Response);
    let mode = if streaming {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    match client {
        Client::Chat => {
            let mut egress = ck_translate::chat::egress::Egress::new(owner, id, op, mode, true, |_| {}).unwrap();
            deliver(streams, owner, &mut egress)
        }
        Client::Anthropic => {
            let mut egress = anthropic::egress::Egress::new(owner, id, op, mode, |_| {}).unwrap();
            deliver(streams, owner, &mut egress)
        }
        Client::Responses => {
            let mut egress = support::responses_egress(owner, op, mode).unwrap();
            deliver(streams, owner, &mut egress)
        }
        Client::Gemini => {
            let mut egress = gemini::egress::Egress::new(owner, id, op, mode, |_| {}).unwrap();
            deliver(streams, owner, &mut egress)
        }
    }
}

/// The usage facts an attempt reports, by kind.
#[derive(Default)]
struct Facts(std::sync::Mutex<Vec<&'static str>>);

impl UsageObserver for Facts {
    fn request(&self, _: ck_provider::format::Format, _: &[u8]) {
        self.0.lock().unwrap().push("request");
    }
}

/// The attempt's usage sink gets request-side facts only; the response's usage
/// reaches accounting through the canonical stream alone, buffered or streamed.
#[tokio::test]
async fn response_usage_reaches_accounting_only_through_the_canonical_stream() {
    for name in ["claude_model_execute", "claude_stream_claude_model"] {
        let s = scenario(name);
        let facts = std::sync::Arc::new(Facts::default());
        let streams = Streams::new();
        let sink = UsageSink::new(facts.clone());
        let run = run_with(&streams, &s, sink.clone()).await;
        assert!(sink.sent(), "{name}: the attempt's own sink knows of the send");
        let (outcome, published, _) = produce(&streams, run.started.expect("the upstream answers")).await;
        outcome.expect("the answer completes");
        assert!(
            usage(&published).is_some(),
            "{name}: the canonical stream carries the usage"
        );
        assert_eq!(*facts.0.lock().unwrap(), ["request"], "{name}: request-side facts only");
    }
}

/// How an upstream answer ends.
#[derive(Clone, Copy, Debug)]
enum End {
    /// The whole body and its terminating chunk.
    Complete,
    /// A chunked body closed after this many events, with no terminating chunk.
    AfterEvents(usize),
    /// A chunked body closed inside its last line, which holds whole JSON but no newline.
    InLastLine,
    /// A `content-length` body closed after its first event with bytes still owed.
    Short,
}

/// An event of a Claude-model answer whose usage object is `counts`, with a finish reason
/// when `finished`.
fn usage_event(counts: &str, finished: bool) -> String {
    let finish = if finished { r#","finishReason":"STOP""# } else { "" };
    format!(
        r#"data: {{"response":{{"candidates":[{{"content":{{"role":"model","parts":[{{"text":"hi"}}]}}{finish}}}],"usageMetadata":{counts},"modelVersion":"gemini-3-flash","responseId":"resp-early"}},"traceId":"early"}}"#
    )
}

/// An answer that ends before its body does fails the attempt with exactly one error on
/// every client protocol; a complete one completes. Rows: scenario; end; the events replacing
/// the scenario's body, as (usage object, finish reason) (`None` keeps the recording); and the
/// input, output, cache-read and total counts the canonical stream holds afterwards. A count is
/// present exactly when the upstream sent it in a complete line, zero included, and holds the
/// latest report of that field, even when a later usage object leaves it out; no estimate or
/// default fills the gap. A total the upstream did not send is input plus output when both are
/// known. Cut and complete answers follow the same rule (owner ruling, 2026-11-16).
#[tokio::test]
async fn an_upstream_answer_publishes_its_outcome_and_reported_usage() {
    type Counts = (Option<u64>, Option<u64>, Option<u64>, Option<u64>);
    type Row = (&'static str, End, Option<&'static [(&'static str, bool)]>, Counts);
    let rows: [Row; 23] = [
        ("gemini_stream", End::InLastLine, None, (Some(5), None, None, Some(5))),
        ("openai_stream", End::InLastLine, None, (None, None, None, None)),
        ("responses_stream", End::InLastLine, None, (None, None, None, None)),
        (
            "claude_stream_claude_model",
            End::InLastLine,
            None,
            (None, None, None, None),
        ),
        (
            "claude_stream_claude_model",
            End::AfterEvents(1),
            None,
            (None, None, None, None),
        ),
        (
            "claude_stream_gemini_model",
            End::InLastLine,
            None,
            (Some(5), None, None, Some(5)),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(1),
            Some(&[(r#"{"promptTokenCount":0,"candidatesTokenCount":3}"#, false)]),
            (Some(0), Some(3), None, Some(3)),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(1),
            Some(&[(r#"{"candidatesTokenCount":0}"#, false)]),
            (None, Some(0), None, None),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(1),
            Some(&[(r#"{"promptTokenCount":5}"#, false)]),
            (Some(5), None, None, None),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(1),
            Some(&[(r#"{"promptTokenCount":5}"#, true)]),
            (Some(5), None, None, None),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(1),
            Some(&[(
                r#"{"promptTokenCount":5,"candidatesTokenCount":0,"totalTokenCount":9}"#,
                true,
            )]),
            (Some(5), Some(0), None, Some(9)),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(2),
            Some(&[
                ("{}", false),
                (r#"{"promptTokenCount":5,"candidatesTokenCount":3}"#, false),
            ]),
            (Some(5), Some(3), None, Some(8)),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(1),
            Some(&[(
                r#"{"promptTokenCount":5,"candidatesTokenCount":3,"cachedContentTokenCount":2}"#,
                false,
            )]),
            (Some(5), Some(3), Some(2), Some(8)),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(2),
            Some(&[
                (r#"{"promptTokenCount":5,"cachedContentTokenCount":2}"#, false),
                (r#"{"promptTokenCount":5}"#, true),
            ]),
            (Some(5), None, Some(2), None),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(3),
            Some(&[
                ("{}", false),
                (r#"{"promptTokenCount":5,"candidatesTokenCount":3}"#, false),
                (r#"{"promptTokenCount":6}"#, true),
            ]),
            (Some(6), Some(3), None, Some(9)),
        ),
        (
            "claude_stream_gemini_model",
            End::AfterEvents(3),
            Some(&[
                ("{}", false),
                (r#"{"candidatesTokenCount":0}"#, false),
                (r#"{"promptTokenCount":6}"#, true),
            ]),
            (Some(6), Some(0), None, Some(6)),
        ),
        (
            "gemini_stream",
            End::AfterEvents(1),
            None,
            (Some(5), None, None, Some(5)),
        ),
        ("gemini_stream", End::Short, None, (Some(5), None, None, Some(5))),
        (
            "claude_stream_gemini_model",
            End::Complete,
            Some(&[(r#"{"promptTokenCount":5,"totalTokenCount":9}"#, true)]),
            (Some(5), None, None, Some(9)),
        ),
        (
            "claude_stream_gemini_model",
            End::Complete,
            Some(&[(r#"{"promptTokenCount":5}"#, true)]),
            (Some(5), None, None, None),
        ),
        (
            "claude_stream_gemini_model",
            End::Complete,
            Some(&[(r#"{"candidatesTokenCount":0}"#, true)]),
            (None, Some(0), None, None),
        ),
        (
            "claude_stream_gemini_model",
            End::Complete,
            Some(&[(r#"{"cachedContentTokenCount":2}"#, true)]),
            (None, None, Some(2), None),
        ),
        (
            "claude_stream_gemini_model",
            End::Complete,
            Some(&[(r#"{"totalTokenCount":9}"#, true)]),
            (None, None, None, Some(9)),
        ),
    ];
    for (name, end, events, want) in rows {
        let s = scenario(name);
        let mut body = s["upstream"]["body"].as_str().unwrap().to_owned();
        if let Some(events) = events {
            let events: Vec<String> = events.iter().map(|(c, f)| usage_event(c, *f)).collect();
            let mut replaced = events.join("\r\n\r\n") + "\r\n\r\n";
            // A cut needs bytes after it; the recording's later events supply them unsent.
            if !matches!(end, End::Complete) {
                replaced.push_str(&body[body.find("\r\n\r\n").unwrap() + 4..]);
            }
            body = replaced;
        }
        let after = |n: usize| body.match_indices("\r\n\r\n").nth(n - 1).unwrap().0 + 4;
        let reply = match end {
            End::Complete => Reply::sse(body),
            End::AfterEvents(n) => Reply::sse(body.clone()).cut_after(after(n)),
            End::InLastLine => {
                let last = body.trim_end().len();
                Reply::sse(body).cut_after(last)
            }
            End::Short => {
                let first = after(1);
                Reply::sse(body[..first].to_owned()).short_by(body.len() - first)
            }
        };
        let row = format!("{name} {end:?} {events:?}");
        let streams = Streams::new();
        let upstream = StreamUpstream::start([reply]).await;
        let run = run_on(&streams, &s, &upstream, UsageSink::default()).await;
        let started = run.started.unwrap_or_else(|e| panic!("{row}: {}", e.status));
        let (outcome, published, _) = produce(&streams, started).await;
        let complete = matches!(end, End::Complete);
        assert_eq!(outcome.is_ok(), complete, "{row}: only a complete answer completes");
        let terminal = if complete {
            Terminal::Done
        } else {
            Terminal::UpstreamError
        };
        assert_eq!(published.terminal, Some(terminal), "{row}");
        let errors = published
            .records
            .iter()
            .filter(|r| r.starts_with(b"event: x_ck.error\n"))
            .count();
        assert_eq!(errors, usize::from(!complete), "{row}: error records");
        let usage = usage(&published);
        let count = |key: &str| usage.as_ref().and_then(|u| u[key].as_u64());
        let got = (
            count("input_tokens"),
            count("output_tokens"),
            count("cache_read_tokens"),
            count("total_tokens"),
        );
        assert_eq!(got, want, "{row}: published usage");
    }
}
