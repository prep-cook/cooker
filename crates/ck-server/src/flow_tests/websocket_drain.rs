use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::chat_rejection::{configured_quota_runtime, start_owner_chat};
use super::*;
use crate::testing::Counts;

const EVENTS: [&str; 4] = [
    r#"{"type":"response.created","sequence_number":0,"response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"in_progress","output":[]}}"#,
    r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
    r#"{"type":"response.content_part.added","item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":""}}"#,
    r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"hi"}"#,
];

const ENDING: &str = r#"{"type":"response.completed","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"completed","output":[],"usage":{"input_tokens":7,"output_tokens":1,"total_tokens":8}}}"#;

/// Answers each create with `opening`, and with the ending events once `end` fires. Reports every
/// frame's type, then `closed`.
async fn serve(
    mut ws: WebSocket,
    opening: &'static [&'static str],
    end: Arc<tokio::sync::Notify>,
    seen: mpsc::UnboundedSender<String>,
) {
    loop {
        let frame = tokio::select! {
            frame = ws.recv() => frame,
            () = end.notified() => {
                for event in [EVENTS[0], ENDING] {
                    ws.send(Message::Text(event.into())).await.unwrap();
                }
                continue;
            }
        };
        let Some(Ok(Message::Text(frame))) = frame else { break };
        let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
        if frame["type"] == "response.create" {
            for event in opening {
                ws.send(Message::Text((*event).into())).await.unwrap();
            }
        }
        seen.send(frame["type"].as_str().unwrap().to_owned()).unwrap();
    }
    seen.send("closed".to_owned()).unwrap();
}

struct Departed {
    _dir: tempfile::TempDir,
    counts: Arc<Counts>,
    writer: ck_quota::Writer,
    rt: Arc<Runtime>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    frames: mpsc::UnboundedReceiver<String>,
}

/// An upstream whose sockets [`serve`].
fn socket_upstream(
    opening: &'static [&'static str],
    end: Arc<tokio::sync::Notify>,
    seen: mpsc::UnboundedSender<String>,
) -> axum::Router {
    axum::Router::new().fallback(move |upgrade: WebSocketUpgrade| {
        let (seen, end) = (seen.clone(), end.clone());
        async move { upgrade.on_upgrade(move |ws| serve(ws, opening, end, seen)) }
    })
}

/// A client socket on the server at `addr`, opened with `demo-key`.
pub(super) async fn connect(addr: std::net::SocketAddr) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    let mut request = format!("ws://{addr}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer demo-key".parse().unwrap());
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio_tungstenite::client_async(request, stream).await.unwrap().0
}

#[tokio::test]
async fn append_is_refused_and_an_unsupported_type_is_echoed_only_in_part() {
    let (_, addr, server) = serving("access: {api-keys: [demo-key]}\n").await;
    let mut client = connect(addr).await;
    for (kind, echoed) in [
        ("response.append", "response.append"),
        ("response.nope", "response.nope"),
        (&"<".repeat(1 << 20), &"\\u003c".repeat(64)),
    ] {
        let frame = format!(r#"{{"type":"{kind}","model":"fast","input":"hi"}}"#);
        client.send(tungstenite::Message::text(frame)).await.unwrap();
        let reply = client.next().await.unwrap().unwrap();
        assert_eq!(
            reply.to_text().unwrap(),
            format!(
                r#"{{"type":"error","status":400,"error":{{"message":"unsupported websocket request type: {echoed}","type":"invalid_request_error","param":null,"code":null}}}}"#
            )
        );
    }
    server.abort();
}

/// A turn on `app` whose client left; [`begun`] says when.
async fn departed(
    app: axum::Router,
    websockets: bool,
    frames: mpsc::UnboundedReceiver<String>,
    delta: bool,
) -> Departed {
    begun(app, websockets, frames, delta).await.1
}

/// A turn on `app` that sent its client the text delta, or that upstream has the request of,
/// whose first report in `frames` says so. The client is still connected.
async fn begun(
    app: axum::Router,
    websockets: bool,
    mut frames: mpsc::UnboundedReceiver<String>,
    delta: bool,
) -> (tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, Departed) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, app).into_future());
    let entries = format!(
        "api-keys:\n  codex:\n    - {{base-url: 'http://{base}/v1', models: [{{name: gpt-5.4, alias: fast}}], keys: [{{api-key: key-a, websockets: {websockets}}}]}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "codex").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));

    let mut client = connect(addr).await;
    client
        .send(tungstenite::Message::text(
            r#"{"type":"response.create","model":"fast","input":"hi","store":false}"#,
        ))
        .await
        .unwrap();
    assert_eq!(frames.recv().await.unwrap(), "response.create");
    if delta {
        while !client
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap()
            .contains("output_text.delta")
        {}
    }
    let turn = Departed {
        _dir: dir,
        counts,
        writer,
        rt,
        server,
        frames,
    };
    (client, turn)
}

fn outcomes() -> Vec<Selected> {
    OWNER_RESULTS.with_borrow(|probe| {
        let results = probe.as_ref().unwrap();
        results.iter().map(|(_, outcome)| outcome.clone()).collect()
    })
}

/// Waits until the turn has given back its slot, then its lease.
async fn released(rt: &Runtime) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.control.request_ids().live() != 0 || outcomes().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the slot and the lease are released");
}

#[tokio::test]
async fn a_departed_clients_turn_is_read_for_thirty_seconds() {
    let (seen, frames) = mpsc::unbounded_channel();
    let app = socket_upstream(&EVENTS, Arc::default(), seen);
    let mut turn = departed(app, true, frames, true).await;
    assert_eq!(turn.frames.recv().await.unwrap(), "response.interrupt");

    tokio::time::pause();
    let left = tokio::time::Instant::now();
    assert_eq!(
        turn.rt.control.request_ids().live(),
        1,
        "the slot is held during the drain"
    );
    let closed = tokio::time::timeout(Duration::from_secs(60), turn.frames.recv()).await;
    assert_eq!(closed.expect("the socket closes").unwrap(), "closed");
    let waited = left.elapsed();
    assert!(
        (Duration::from_secs(29)..Duration::from_secs(32)).contains(&waited),
        "{waited:?}"
    );
    released(&turn.rt).await;
    assert_eq!(outcomes(), [Selected::Cancelled]);
    turn.server.abort();
    turn.writer.shutdown().await.unwrap();
    assert_eq!(turn.counts.used("key-2"), 0);
}

/// The client leaves before the first deliverable event: the credential's lease stays with
/// the turn until upstream ends it, and takes its outcome.
/// The key is checked again at every turn; the turn under way when it changes goes on.
#[tokio::test]
async fn a_later_turn_is_refused_once_the_key_is_off_expired_or_at_its_limit() {
    const OPENED: &[&str] = &[EVENTS[0]];
    let (seen, frames) = mpsc::unbounded_channel();
    let end = Arc::<tokio::sync::Notify>::default();
    let app = socket_upstream(OPENED, end.clone(), seen);
    let (mut client, mut turn) = begun(app, true, frames, false).await;
    let rt = turn.rt.clone();
    let change = |edit: &dyn Fn(&mut ck_config::ClientKey)| {
        let mut config = (*rt.config()).clone();
        edit(&mut config.client_keys[1]);
        assert!(rt.publish_config(config));
    };
    let create =
        || tungstenite::Message::text(r#"{"type":"response.create","model":"fast","input":"hi","store":false}"#);
    change(&|key| key.disabled = true);
    end.notify_one();
    received(&mut client, "response.completed").await;
    client.send(create()).await.unwrap();
    received(&mut client, "API key is disabled").await;
    change(&|key| {
        key.disabled = false;
        key.expires_at = Some(chrono::DateTime::UNIX_EPOCH);
    });
    client.send(create()).await.unwrap();
    received(&mut client, "API key has expired").await;
    // The first turn used 8 tokens.
    let limit = |tokens| {
        change(&|key| {
            key.expires_at = None;
            key.limit.as_mut().unwrap().amount = ck_config::LimitAmount::Tokens(tokens);
        });
    };
    limit(8);
    client.send(create()).await.unwrap();
    received(&mut client, "insufficient_quota").await;
    assert!(turn.frames.try_recv().is_err(), "a refused turn reached upstream");
    limit(9);
    client.send(create()).await.unwrap();
    let sent = tokio::time::timeout(Duration::from_secs(5), turn.frames.recv()).await;
    assert_eq!(sent.unwrap().unwrap(), "response.create");
}

/// A socket opened from another computer with the last client key gets no turn once that key is
/// removed.
#[tokio::test]
async fn a_remote_socket_gets_no_turn_once_no_client_key_is_left() {
    let rt = crate::testing::runtime("access: {api-keys: [demo-key]}\n").await;
    let remote = std::net::SocketAddr::from(([192, 0, 2, 7], 1));
    let app = crate::routes::router(rt.clone()).layer(axum::Extension(axum::extract::ConnectInfo(remote)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let mut client = connect(addr).await;
    let mut config = (*rt.config()).clone();
    config.client_keys.clear();
    assert!(rt.publish_config(config));
    let create = r#"{"type":"response.create","model":"fast","input":"hi","store":false}"#;
    client.send(tungstenite::Message::text(create)).await.unwrap();
    received(&mut client, "only this computer is accepted").await;
    server.abort();
}

/// Removing a login closes the upstream socket it serves, also under a running turn.
#[tokio::test]
async fn a_removed_logins_upstream_socket_closes() {
    let (seen, frames) = mpsc::unbounded_channel();
    let (_client, mut turn) = begun(socket_upstream(&EVENTS, Arc::default(), seen), true, frames, true).await;
    turn.rt.store().reconcile(Vec::new());
    let closed = async { while turn.frames.recv().await.unwrap() != "closed" {} };
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("the socket closes");
}

/// Reads until a frame contains `text`.
async fn received(client: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, text: &str) {
    let mut frame = String::new();
    while !frame.contains(text) {
        let next = tokio::time::timeout(Duration::from_secs(5), client.next()).await;
        frame = next.expect(text).unwrap().unwrap().into_text().unwrap().to_string();
    }
}

#[tokio::test]
async fn a_departed_clients_lease_is_held_until_upstream_ends_the_turn() {
    let (seen, frames) = mpsc::unbounded_channel();
    let end = Arc::new(tokio::sync::Notify::new());
    let turn = departed(socket_upstream(&[], end.clone(), seen), true, frames, false).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(turn.rt.control.request_ids().live(), 1);
    assert_eq!(outcomes(), [], "the lease is held during the drain");
    end.notify_one();
    released(&turn.rt).await;
    assert_eq!(outcomes(), [Selected::Success]);
    turn.server.abort();
    turn.writer.shutdown().await.unwrap();
    assert_eq!(turn.counts.used("key-2"), 8);
}

/// The upstream refuses every upgrade: a turn goes over HTTP, and a warm-up is answered without the
/// upstream, which is no result of the credential.
#[tokio::test]
async fn a_warm_up_whose_upgrade_is_refused_has_no_outcome() {
    use axum::extract::ws::rejection::WebSocketUpgradeRejection;

    let (seen, frames) = mpsc::unbounded_channel();
    let app = axum::Router::new().fallback(move |upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>| {
        let seen = seen.clone();
        async move {
            if upgrade.is_ok() {
                return StatusCode::UPGRADE_REQUIRED.into_response();
            }
            seen.send("response.create".to_owned()).unwrap();
            let events = format!("data: {}\n\ndata: {ENDING}\n\n", EVENTS[0]);
            ([("content-type", "text/event-stream")], events).into_response()
        }
    });
    let (mut client, mut turn) = begun(app, true, frames, false).await;
    received(&mut client, "response.completed").await;
    released(&turn.rt).await;
    assert_eq!(outcomes(), [Selected::Success]);
    let warm_up = r#"{"type":"response.create","model":"fast","input":"hi","store":false,"generate":false}"#;
    client.send(tungstenite::Message::text(warm_up)).await.unwrap();
    received(&mut client, "response.completed").await;
    released(&turn.rt).await;
    assert_eq!(outcomes(), [Selected::Success], "only the turn counts");
    assert_eq!(turn.rt.store.stats().failure, 0);
    assert!(turn.frames.try_recv().is_err(), "the warm-up reached upstream");
    turn.server.abort();
    turn.writer.shutdown().await.unwrap();
    assert_eq!(turn.counts.used("key-2"), 8);
}

/// Over HTTP the limit covers the wait for the response headers and the body together.
#[tokio::test]
async fn a_departed_clients_http_turn_has_one_limit() {
    let (seen, frames) = mpsc::unbounded_channel();
    let app = axum::Router::new().fallback(move || {
        let seen = seen.clone();
        async move {
            seen.send("response.create".to_owned()).unwrap();
            tokio::time::sleep(Duration::from_secs(20)).await;
            let opening = futures_util::stream::iter([Ok::<_, std::io::Error>(format!("data: {}\n\n", EVENTS[0]))]);
            let body = Body::from_stream(opening.chain(futures_util::stream::pending()));
            ([("content-type", "text/event-stream")], body)
        }
    });
    let turn = departed(app, false, frames, false).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::pause();
    let left = tokio::time::Instant::now();
    assert_eq!(turn.rt.control.request_ids().live(), 1);
    tokio::time::timeout(Duration::from_secs(90), async {
        while turn.rt.control.request_ids().live() != 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the slot is released");
    let waited = left.elapsed();
    assert!(
        (Duration::from_secs(28)..Duration::from_secs(32)).contains(&waited),
        "{waited:?}"
    );
    turn.server.abort();
    turn.writer.shutdown().await.unwrap();
    assert_eq!(turn.counts.used("key-2"), 0);
}

/// An HTTP upstream that reports each request, then sends no response headers.
fn silent_upstream(seen: mpsc::UnboundedSender<String>) -> axum::Router {
    axum::Router::new().fallback(move || {
        seen.send("response.create".to_owned()).unwrap();
        std::future::pending::<()>()
    })
}

/// A gateway shutdown ends a turn whose client is still connected: the credential did not
/// fail, whether upstream had answered or not.
#[tokio::test]
async fn a_shutdown_is_not_a_failure_of_the_credential() {
    for (case, websockets, delta) in [
        ("no response headers", false, false),
        ("no event on the socket", true, false),
        ("after the text delta", true, true),
    ] {
        let (seen, frames) = mpsc::unbounded_channel();
        let app = match (websockets, delta) {
            (false, _) => silent_upstream(seen),
            (true, false) => socket_upstream(&[], Arc::default(), seen),
            (true, true) => socket_upstream(&EVENTS, Arc::default(), seen),
        };
        let (_client, turn) = begun(app, websockets, frames, delta).await;
        turn.rt.begin_shutdown();
        tokio::time::timeout(Duration::from_secs(5), turn.rt.tasks.wait())
            .await
            .expect("the turn's task ends");
        assert!(
            outcomes().iter().all(|outcome| *outcome == Selected::Cancelled),
            "{case}: {:?}",
            outcomes()
        );
        assert_eq!(turn.rt.store.stats().failure, 0, "{case}");
        let credential = &turn.rt.store.snapshot()[0].id;
        assert!(turn.rt.cooldowns(credential).is_empty(), "{case}");
        turn.server.abort();
        turn.writer.shutdown().await.unwrap();
        assert_eq!(turn.counts.used("key-2"), 0);
    }
}

/// The producer runs beside the finalizer here, so it can see the upstream socket close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shutdown_ends_the_turn_before_it_closes_the_upstream_socket() {
    let (seen, frames) = mpsc::unbounded_channel();
    let (_client, turn) = begun(socket_upstream(&EVENTS, Arc::default(), seen), true, frames, true).await;
    turn.rt.begin_shutdown();
    tokio::time::timeout(Duration::from_secs(5), turn.rt.tasks.wait())
        .await
        .expect("the turn's task ends");
    assert_eq!(turn.rt.store.stats().failure, 0);
    turn.server.abort();
    turn.writer.shutdown().await.unwrap();
}

/// The same for a client that left before the response headers, once its thirty seconds pass.
#[tokio::test]
async fn a_departed_clients_unanswered_turn_is_not_a_failure_of_the_credential() {
    let (seen, frames) = mpsc::unbounded_channel();
    let turn = departed(silent_upstream(seen), false, frames, false).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    turn.rt.tasks.close();
    tokio::time::pause();
    let left = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(90), turn.rt.tasks.wait())
        .await
        .expect("the turn's task ends");
    assert!(left.elapsed() > Duration::from_secs(28), "{:?}", left.elapsed());
    assert_eq!(turn.rt.store.stats().failure, 0, "{:?}", outcomes());
    turn.server.abort();
    turn.writer.shutdown().await.unwrap();
}

/// A committed HTTP stream goes on when the listener has drained; the end of the shutdown's
/// limit cuts it. The usage reported so far is charged and the credential did not fail.
#[tokio::test]
async fn a_shutdown_cuts_an_http_stream_only_at_its_limit() {
    use tokio::io::AsyncReadExt as _;

    const FIRST: &str = "data: {\"id\":\"a\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7}}\n\n";
    let app = axum::Router::new().fallback(|| async {
        let opening = futures_util::stream::iter([Ok::<_, std::io::Error>(FIRST)]);
        let body = Body::from_stream(opening.chain(futures_util::stream::pending()));
        ([("content-type", "text/event-stream")], body)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut entries = two_entries(&base, &base);
    entries.truncate(entries.find("    - {name: up-b").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    let body = r#"{"model":"up-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let (mut client, server) = start_owner_chat(&rt, body).await;
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("partial") {
        assert_ne!(client.read_buf(&mut seen).await.unwrap(), 0);
    }

    rt.begin_shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!((rt.control.request_ids().live(), outcomes()), (1, vec![]));
    rt.response_cut.cancel();
    tokio::time::timeout(Duration::from_secs(5), rt.tasks.wait())
        .await
        .expect("the stream's task ends");
    assert_eq!(outcomes(), [Selected::Cancelled]);
    assert_eq!(rt.store.stats().failure, 0);
    let rest = response_text(&mut client).await;
    assert!(!rest.contains("[DONE]") && !rest.ends_with("0\r\n\r\n"), "{rest}");
    server.abort();
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 7);
}
