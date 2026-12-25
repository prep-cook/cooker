use std::sync::Mutex;

use axum::extract::State as AxumState;
use ck_provider::exec_session::Frame;
use futures_util::future::BoxFuture;
use tokio::sync::mpsc;

use super::super::relay::{Events, Hold, MediaRelay, MediaSession, NewSession, RelayError, Route, Rtp};
use super::*;

#[derive(Default)]
struct FakeSession {
    downstream: String,
    answer_error: Option<RelayError>,
    upstream_answer: Mutex<String>,
    call_id: Mutex<String>,
    call_id_at_accept: Mutex<String>,
    closed: Mutex<Option<String>>,
    events: Mutex<Option<Events>>,
}

/// The far ends of a fake call's data channel: what each peer sends, and what reaches it.
struct Peers {
    client: mpsc::Sender<Frame>,
    to_client: mpsc::Receiver<Frame>,
    upstream: mpsc::Sender<Frame>,
    to_upstream: mpsc::Receiver<Frame>,
}

impl FakeSession {
    fn with_events(&self) -> Peers {
        let (client, from_client) = mpsc::channel(8);
        let (to_client_tx, to_client) = mpsc::channel(8);
        let (upstream, from_upstream) = mpsc::channel(8);
        let (to_upstream_tx, to_upstream) = mpsc::channel(8);
        *self.events.lock().unwrap() = Some(Events {
            from_client,
            to_client: to_client_tx,
            from_upstream,
            to_upstream: to_upstream_tx,
        });
        Peers {
            client,
            to_client,
            upstream,
            to_upstream,
        }
    }
}

impl MediaSession for FakeSession {
    fn accept_upstream_answer(&self, answer: String) -> BoxFuture<'_, Result<String, RelayError>> {
        Box::pin(async move {
            *self.upstream_answer.lock().unwrap() = answer;
            *self.call_id_at_accept.lock().unwrap() = self.call_id.lock().unwrap().clone();
            match &self.answer_error {
                Some(e) => Err(e.clone()),
                None => Ok(self.downstream.clone()),
            }
        })
    }
    fn set_call_id(&self, call_id: &str) {
        *self.call_id.lock().unwrap() = call_id.into();
    }
    fn events(&self) -> Option<Events> {
        self.events.lock().unwrap().take()
    }
    fn rtp(&self) -> Rtp {
        Rtp {
            client: [3, 30],
            upstream: [4, 40],
        }
    }
    fn close(&self, reason: &str) {
        self.closed.lock().unwrap().get_or_insert_with(|| reason.into());
    }
}

struct FakeRelay {
    session: Arc<FakeSession>,
    error: Option<RelayError>,
    seen: Mutex<Option<(String, Route)>>,
}

impl MediaRelay for FakeRelay {
    fn new_session(&self, offer: String, route: Route, _: Hold) -> BoxFuture<'_, NewSession> {
        Box::pin(async move {
            *self.seen.lock().unwrap() = Some((offer, route));
            match &self.error {
                Some(e) => Err(e.clone()),
                None => Ok((
                    self.session.clone() as Arc<dyn MediaSession>,
                    "v=0\r\no=gateway-offer\r\n".to_owned(),
                )),
            }
        })
    }
}

type Seen = Arc<Mutex<Vec<Bytes>>>;

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A proxy whose upstream answers `status` with `location`, and its live state.
async fn start(
    relay: Option<Arc<FakeRelay>>,
    status: u16,
    location: Option<&'static str>,
    yaml: &str,
) -> (String, Arc<Live>, Seen) {
    let (proxy, live, seen, _) = start_runtime(relay, status, location, yaml).await;
    (proxy, live, seen)
}

/// [`start`] and its runtime.
async fn start_runtime(
    relay: Option<Arc<FakeRelay>>,
    status: u16,
    location: Option<&'static str>,
    yaml: &str,
) -> (String, Arc<Live>, Seen, Arc<Runtime>) {
    let seen = Seen::default();
    let upstream = axum::Router::new()
        .fallback(move |AxumState(seen): AxumState<Seen>, body: Bytes| async move {
            seen.lock().unwrap().push(body);
            let mut response = (StatusCode::from_u16(status).unwrap(), "v=0\r\no=upstream-answer\r\n").into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
            if let Some(location) = location {
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_static(location));
            }
            response
        })
        .with_state(seen.clone());
    let upstream_url = serve(upstream).await;
    let executor = ck_provider::codex::CodexExecutor::with_client(
        wreq::Client::new(),
        ck_provider::codex_oauth::CodexOAuth::new(wreq::Client::new()),
    )
    .with_live_endpoints(format!("{upstream_url}/calls"), format!("{upstream_url}/v1"));
    let meta = serde_json::json!({
        "type": "codex", "access_token": "oauth-token", "email": "voice@example.com",
        // Go's test uses a SOCKS URL; `direct` proves the same precedence while the
        // upstream call still reaches the loopback mock.
        "proxy_url": "direct",
    });
    let credential = ck_provider::credential::Credential::from_file(
        std::path::Path::new("/fake"),
        std::path::Path::new("/fake/codex-user.json"),
        meta.as_object().unwrap().clone(),
    )
    .unwrap();
    let rt = crate::realtime::fixture::realtime_test_runtime(
        ck_config::Config::parse(yaml).unwrap(),
        vec![credential],
        executor,
    )
    .await;
    let mut live = Live::default();
    live.relays.fixed = relay.map(|r| r as Arc<dyn MediaRelay>);
    let live = Arc::new(live);
    let app = axum::Router::new()
        .merge(super::super::routes_with(&rt, live.clone()))
        .with_state(rt.clone());
    // The process access log, which times each inference request.
    let app = crate::observability::api::router(&rt, app);
    (serve(app).await, live, seen, rt)
}

const BOUNDARY: &str = "media-relay-boundary";

async fn post(proxy: &str) -> wreq::Response {
    post_to(proxy, "/v1/live").await
}

async fn post_to(proxy: &str, path: &str) -> wreq::Response {
    let body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"sdp\"\r\n\r\nv=0\r\no=desktop-offer\r\n\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"session\"\r\n\r\n{{\"model\":\"gpt-live-1-codex\"}}\r\n--{BOUNDARY}--\r\n"
    );
    wreq::Client::new()
        .post(format!("{proxy}{path}"))
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .header("x-forwarded-for", "203.0.113.1")
        .header("x-forwarded-for", "203.0.113.2")
        .header("user-agent", "usage-agent/1")
        .body(body)
        .send()
        .await
        .unwrap()
}

fn fake(answer_error: Option<RelayError>, error: Option<RelayError>) -> Arc<FakeRelay> {
    Arc::new(FakeRelay {
        session: Arc::new(FakeSession {
            downstream: "v=0\r\no=downstream-answer\r\n".into(),
            answer_error,
            ..FakeSession::default()
        }),
        error,
        seen: Mutex::default(),
    })
}

#[tokio::test]
async fn relays_sdp_both_ways_and_keeps_the_session_with_the_call() {
    let relay = fake(None, None);
    let (proxy, live, seen) = start(
        Some(relay.clone()),
        201,
        Some("/v1/live/call-123"),
        "requests: {proxy-url: http://global-proxy.example:8080}",
    )
    .await;
    let response = post(&proxy).await;
    assert_eq!(response.status().as_u16(), 201);
    assert_eq!(response.headers()["content-type"], "application/sdp");
    assert_eq!(response.text().await.unwrap(), "v=0\r\no=downstream-answer\r\n");
    let (offer, route) = relay.seen.lock().unwrap().take().unwrap();
    assert_eq!(offer, "v=0\r\no=desktop-offer\r\n");
    assert_eq!(
        ck_provider::proxy::Proxy::parse(&route.proxy_url),
        ck_provider::proxy::Proxy::Direct,
        "the credential's proxy wins over the global one"
    );
    assert_eq!(route.credential, "voice@example.com");
    assert!(!route.auth_index.is_empty());
    let sent: serde_json::Value = serde_json::from_slice(&seen.lock().unwrap()[0]).unwrap();
    assert_eq!(
        sent["sdp"], "v=0\r\no=gateway-offer\r\n",
        "the relay's offer goes upstream"
    );
    assert_eq!(sent["session"]["model"], "gpt-live-1-codex");
    let session = &relay.session;
    assert_eq!(*session.upstream_answer.lock().unwrap(), "v=0\r\no=upstream-answer\r\n");
    assert_eq!(
        *session.call_id_at_accept.lock().unwrap(),
        "call-123",
        "call ID set before the answer"
    );
    assert!(session.closed.lock().unwrap().is_none(), "retained session stays open");
    assert!(live.calls.peek("call-123").unwrap().media.is_some());
}

/// No media goes straight to the upstream: without a relay, in a default build or with
/// `codex.live-media-relay` disabled, every call answers 501 before the upstream is asked.
#[tokio::test]
async fn calls_without_the_relay_answer_501() {
    let (proxy, live, seen) = start(None, 201, Some("/v1/live/call-1"), "{}").await;
    let message = "WebRTC calls are not available on this server; connect over the Realtime WebSocket instead";
    // (route, response body)
    let rows = [
        ("/v1/live", format!(r#"{{"error":"{message}"}}"#)),
        (
            "/v1/realtime/calls",
            format!(
                r#"{{"error":{{"message":"{message}","type":"not_supported_error","param":null,"code":"realtime_capability_not_supported"}}}}"#
            ),
        ),
    ];
    for (path, body) in rows {
        let response = post_to(&proxy, path).await;
        assert_eq!(response.status().as_u16(), 501, "{path}");
        let text = response.text().await.unwrap();
        let got: serde_json::Value = serde_json::from_str(&text).unwrap();
        let want: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got, want, "{path}: {text}");
    }
    assert!(seen.lock().unwrap().is_empty(), "the upstream was never asked");
    assert!(live.calls.peek("call-1").is_none());
}

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogCapture {
    fn ends(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .filter(|line| line.contains("live_session_end"))
            .map(str::to_owned)
            .collect()
    }
}

async fn next(rx: &mut mpsc::Receiver<Frame>) -> Option<Frame> {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("a message within 5 s")
}

fn text(json: &str) -> Frame {
    Frame::Text(Bytes::from(json.to_owned()))
}

#[derive(Clone, Copy, Debug)]
enum Ending {
    ClientClose,
    ClientGone,
    UpstreamClose,
    UpstreamGone,
    Hangup,
}

/// A stored call's `oai-events` data channel is a live session: admitted client messages
/// and upstream messages reach the other peer unchanged and in order, a refused one gets
/// the `error` event and never reaches the upstream, `response.done` usage is recorded per
/// response, and every end logs one `live_session_end`, forgets the call and closes both
/// media peers.
#[tokio::test]
async fn data_channel_runs_as_a_live_session() {
    let capture = LogCapture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let append = r#"{ "type" :"input_audio_buffer.append","audio":"AAAA"}"#;
    let create = r#"{"type":"response.create"}"#;
    let created = r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#;
    let done = r#"{"type":"response.done","response":{"id":"resp_1","status":"completed","usage":{"total_tokens":15,"input_tokens":10,"output_tokens":5}}}"#;
    // (how it ends, cause, initiator, the reason the media closed with)
    let rows = [
        (Ending::ClientClose, "client_close", "client", "client_close"),
        (Ending::ClientGone, "client_gone", "client", "client_gone"),
        (Ending::UpstreamClose, "upstream_close", "upstream", "upstream_close"),
        (Ending::UpstreamGone, "upstream_gone", "upstream", "upstream_gone"),
        (Ending::Hangup, "hangup", "client", "client_hangup"),
    ];
    for (ending, cause, initiator, closed) in rows {
        capture.0.lock().unwrap().clear();
        tracing::callsite::rebuild_interest_cache();
        let relay = fake(None, None);
        let peers = relay.session.with_events();
        let (proxy, live, _, rt) = start_runtime(Some(relay.clone()), 201, Some("/v1/live/call-123"), "{}").await;
        rt.usage_queue().configure(
            true,
            &ck_config::Config::parse("observability: {usage: {usage-statistics-enabled: true}}\n").unwrap(),
        );
        let response = post(&proxy).await;
        assert_eq!(response.status().as_u16(), 201, "{}", response.text().await.unwrap());
        let Peers {
            client,
            upstream,
            to_client: _to_client,
            to_upstream: _to_upstream,
        } = exercise_data_channel(peers, append, create, created, done, ending).await;
        match ending {
            Ending::ClientClose => client.send(Frame::Close(None)).await.unwrap(),
            Ending::ClientGone => drop(client),
            Ending::UpstreamClose => upstream.send(Frame::Close(None)).await.unwrap(),
            Ending::UpstreamGone => drop(upstream),
            // What an accepted hangup does.
            Ending::Hangup => {
                let call = live.calls.peek("call-123").unwrap();
                live.calls.complete(&call, "client_hangup");
            }
        }
        for _ in 0..500 {
            if !capture.ends().is_empty() && live.calls.peek("call-123").is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(live.calls.peek("call-123").is_none(), "{ending:?}: the call ended");
        assert_eq!(
            relay.session.closed.lock().unwrap().as_deref(),
            Some(closed),
            "{ending:?}: both media peers closed"
        );
        assert_channel_settlement(&capture, &rt, ending, cause, initiator).await;
    }
}

async fn exercise_data_channel(
    peers: Peers,
    append: &str,
    create: &str,
    created: &str,
    done: &str,
    ending: Ending,
) -> Peers {
    let Peers {
        client,
        mut to_client,
        upstream,
        mut to_upstream,
    } = peers;

    client.send(text(append)).await.unwrap();
    // Refused: an unknown event, and a model the call was not made for.
    client.send(text(r#"{"type":"bogus.event"}"#)).await.unwrap();
    client
        .send(text(
            r#"{"type":"session.update","session":{"type":"realtime","model":"gpt-other"}}"#,
        ))
        .await
        .unwrap();
    client.send(text(create)).await.unwrap();
    assert_eq!(next(&mut to_upstream).await, Some(text(append)), "{ending:?}");
    for code in ["unknown_event_type", "invalid_value"] {
        let Some(Frame::Text(refused)) = next(&mut to_client).await else {
            panic!("{ending:?}: no error event");
        };
        let refused: serde_json::Value = serde_json::from_slice(&refused).unwrap();
        assert_eq!(refused["type"], "error", "{ending:?}");
        assert_eq!(refused["error"]["code"], code, "{ending:?}: {refused}");
    }
    assert_eq!(
        next(&mut to_upstream).await,
        Some(text(create)),
        "{ending:?}: the refused events never went upstream"
    );
    upstream.send(text(created)).await.unwrap();
    upstream.send(text(done)).await.unwrap();
    assert_eq!(next(&mut to_client).await, Some(text(created)), "{ending:?}");
    assert_eq!(next(&mut to_client).await, Some(text(done)), "{ending:?}");

    Peers {
        client,
        upstream,
        to_client,
        to_upstream,
    }
}

async fn assert_channel_settlement(capture: &LogCapture, rt: &Runtime, ending: Ending, cause: &str, initiator: &str) {
    let ends = capture.ends();
    assert_eq!(ends.len(), 1, "{ending:?}: {ends:?}");
    let end = &ends[0];
    for field in [
        format!("cause=\"{cause}\""),
        format!("initiator=\"{initiator}\""),
        "call_id=\"call-123\"".to_owned(),
        "client_rtp_packets=3".to_owned(),
        "upstream_rtp_bytes=40".to_owned(),
    ] {
        assert!(end.contains(&field), "{ending:?}: {field} missing in {end}");
    }
    for absent in ["ping_interval_s", "input_audio_buffer", "AAAA"] {
        assert!(!end.contains(absent), "{ending:?}: {absent} in {end}");
    }

    let mut kept = Vec::new();
    for _ in 0..500 {
        kept.extend(rt.usage_queue().pop_oldest(10));
        if kept.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    for record in &kept {
        let record: serde_json::Value = serde_json::from_slice(record).unwrap();
        let timings = &record["timings"];
        assert!(timings["client_body_received_ms"].is_i64(), "{ending:?}: {record}");
        assert!(timings["client_first_byte_ms"].is_i64(), "{ending:?}: {record}");
        assert_eq!(record["x_forwarded_for"], "203.0.113.1, 203.0.113.2", "{ending:?}");
        assert_eq!(record["user_agent"], "usage-agent/1", "{ending:?}");
    }
    let mut usage: Vec<(String, Option<u64>, Option<u64>, String)> = kept
        .iter()
        .map(|record| {
            let record: serde_json::Value = serde_json::from_slice(record).unwrap();
            (
                record["usage_scope"].as_str().unwrap_or_default().to_owned(),
                record["tokens"]["input_tokens"].as_u64(),
                record["tokens"]["output_tokens"].as_u64(),
                record["endpoint"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    usage.sort();
    let endpoint = "POST /v1/live".to_owned();
    assert_eq!(
        usage,
        [
            (String::new(), None, None, endpoint.clone()),
            ("response:resp_1".into(), Some(10), Some(5), endpoint),
        ],
        "{ending:?}"
    );
}

#[tokio::test]
async fn unretained_sessions_close_with_request_not_retained() {
    // Upstream rejection: the status passes through.
    let relay = fake(None, None);
    let (proxy, live, _) = start(Some(relay.clone()), 401, Some("/v1/live/call-123"), "{}").await;
    assert_eq!(post(&proxy).await.status().as_u16(), 401);
    assert_eq!(
        relay.session.closed.lock().unwrap().as_deref(),
        Some("request_not_retained")
    );
    assert!(live.calls.peek("call-123").is_none());
    // The relay rejects the upstream answer.
    let relay = fake(Some(RelayError::new("invalid answer")), None);
    let (proxy, live, _) = start(Some(relay.clone()), 201, Some("/v1/live/call-123"), "{}").await;
    let response = post(&proxy).await;
    assert_eq!(response.status().as_u16(), 502);
    assert_eq!(response.text().await.unwrap(), r#"{"error":"invalid answer"}"#);
    assert_eq!(
        relay.session.closed.lock().unwrap().as_deref(),
        Some("request_not_retained")
    );
    assert!(live.calls.peek("call-123").is_none());
    // A relayed call needs a call ID.
    let relay = fake(None, None);
    let (proxy, _, _) = start(Some(relay.clone()), 201, None, "{}").await;
    let response = post(&proxy).await;
    assert_eq!(response.status().as_u16(), 502);
    assert_eq!(
        response.text().await.unwrap(),
        r#"{"error":"Codex live response is missing a valid call ID"}"#
    );
    assert_eq!(
        relay.session.closed.lock().unwrap().as_deref(),
        Some("request_not_retained")
    );
}

#[tokio::test]
async fn relay_failures_never_reach_the_upstream() {
    let relay = fake(None, Some(RelayError::new("Codex live media relay capacity exhausted")));
    let (proxy, _, seen) = start(Some(relay), 201, Some("/v1/live/call-1"), "{}").await;
    let response = post(&proxy).await;
    assert_eq!(response.status().as_u16(), 502);
    assert_eq!(
        response.text().await.unwrap(),
        r#"{"error":"Codex live media relay capacity exhausted"}"#
    );
    assert!(seen.lock().unwrap().is_empty());
    // An unusable relay section answers 503 before any selection.
    let (proxy, _, seen) = start(
        None,
        201,
        Some("/v1/live/call-1"),
        "oauth:\n  providers:\n    codex:\n      live-media-relay:\n        allow-private-remote-ips: true\n        disable-private-remote-ips: true\n",
    )
    .await;
    let response = post(&proxy).await;
    assert_eq!(response.status().as_u16(), 503);
    assert!(response.text().await.unwrap().contains("cannot set both"));
    assert!(seen.lock().unwrap().is_empty());
}

#[path = "http_fence_tests.rs"]
mod fence_tests;
