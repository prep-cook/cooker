use super::*;

/// After xAI ends an idle socket, the next turn dials a new one and sends only its own
/// request: no transcript of the earlier turn is replayed.
#[tokio::test]
async fn the_turn_after_a_closed_socket_dials_and_sends_only_its_request() {
    let upstream = XaiSocket::start([
        Act::send(answer("resp_1")).then(End::Close(1001)),
        Act::send(answer("resp_2")),
    ])
    .await;
    let streams = Streams::new();
    let exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let (outcome, ..) = turn(&streams, &exchange, &executor, &request(json!([user("first")]))).await;
    outcome.unwrap();
    upstream.ended(1).await;
    let (outcome, published, _) = turn(&streams, &exchange, &executor, &request(json!([user("second")]))).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert_eq!(upstream.dials(), 2);
    assert_eq!(upstream.frames()[1]["input"], json!([user("second")]));
}

/// What closes, or leaves, a turn's pooled socket.
#[derive(Clone, Copy, Debug)]
enum Closer {
    /// The client disconnects with the turn in flight.
    CancelInFlight,
    /// The cancel arrives after the turn ended.
    CancelAfterEnd,
    /// The credential store removes this credential, or another one.
    Remove(&'static str),
}

/// Closing a cancelled turn ends the socket of a turn in flight and a credential's removal closes the
/// sockets it serves, so the next turn dials; a late cancel and another credential's
/// removal leave the pooled socket alone.
#[tokio::test]
async fn cancel_and_credential_removal_close_only_their_sockets() {
    let cases = [
        (Closer::CancelInFlight, 2),
        (Closer::CancelAfterEnd, 1),
        (Closer::Remove("xai-test"), 2),
        (Closer::Remove("xai-other"), 1),
    ];
    for (closer, dials) in cases {
        let first = match closer {
            Closer::CancelInFlight => Act::send(created()),
            _ => Act::send(answer("resp_1")),
        };
        let upstream = XaiSocket::start([first, Act::send(answer("resp_2"))]).await;
        let streams = Streams::new();
        let exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
        let executors = executors();
        let executor = &executors.openai.xai;
        let (started, _request) = start(&streams, &exchange, executor, &request(json!([user("hi")]))).await;
        let (started, Some(cancel)) = started.expect("the turn starts") else {
            panic!("the turn runs on the socket")
        };
        match closer {
            Closer::CancelInFlight => {
                cancel.cancel().await;
                cancel.close();
                let (outcome, ..) = produce(&streams, started).await;
                let error = outcome.expect_err("the cancelled turn fails");
                assert_eq!(error.scope, FailureScope::Transport);
            }
            Closer::CancelAfterEnd => {
                produce(&streams, started).await.0.unwrap();
                cancel.cancel().await;
                cancel.close();
            }
            Closer::Remove(id) => {
                produce(&streams, started).await.0.unwrap();
                executors.credential_session_closer()(id);
            }
        }
        if dials == 2 {
            upstream.ended(1).await;
        }
        let (outcome, ..) = turn(&streams, &exchange, executor, &request(json!([user("next")]))).await;
        outcome.unwrap_or_else(|e| panic!("{closer:?}: {e:?}"));
        assert_eq!(upstream.dials(), dials, "{closer:?}");
    }
}

/// A `compaction_trigger` item reaches xAI over the socket as received, and xAI's
/// compaction comes back; nothing calls an HTTP compact.
#[tokio::test]
async fn compaction_trigger_reaches_xai_unchanged() {
    let compaction = json!({"type":"compaction","id":"cmp_1","encrypted_content":"remote-state"});
    let completed = json!({"type":"response.completed","response":response("completed", json!([compaction]))});
    let upstream = XaiSocket::start([Act::send(vec![created().remove(0), completed.to_string()])]).await;
    let streams = Streams::new();
    let exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let trigger = json!({"type":"compaction_trigger","threshold":123});
    let (outcome, published, _) = turn(
        &streams,
        &exchange,
        &executor,
        &request(json!([user("hi"), trigger.clone()])),
    )
    .await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert!(records(&published).concat().contains("remote-state"));
    assert_eq!(upstream.frames()[0]["input"][1], trigger);
    assert_eq!(upstream.shared.script.lock().unwrap().plain_requests, 0);
}

/// A warmup turn (`generate: false`) completes after its `response.created`, which is all
/// xAI sends for it.
#[tokio::test]
async fn a_warmup_turn_completes_after_created() {
    let upstream = XaiSocket::start([Act::send(created())]).await;
    let streams = Streams::new();
    let exchange = Exchange::new(upstream.credential(), MODEL, "/v1/responses");
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let body = json!({"model": MODEL, "generate": false, "input": [user("warm")]}).to_string();
    let (outcome, published, _) = turn(&streams, &exchange, &executor, &body).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert_eq!(upstream.frames()[0]["generate"], false);
}

/// Turns that fail before any frame is sent. A rejected upgrade is the attempt's failure
/// under xAI's status rules (the free-usage retry hint), marked as an upstream attempt by
/// its headers. A turn without its connection's execution session is a gateway defect: an
/// internal error before any dial.
#[tokio::test]
async fn turns_that_fail_before_sending() {
    let upgrades = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = {
        let upgrades = upgrades.clone();
        axum::Router::new().fallback(move || {
            upgrades.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {
                (
                    http::StatusCode::TOO_MANY_REQUESTS,
                    [("content-type", "application/json")],
                    r#"{"code":"subscription:free-usage-exhausted","error":"You've used all the included free usage for now."}"#,
                )
            }
        })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut credential = crate::support::credential("xai", &format!("http://{addr}/v1"), TOKEN);
    credential.attributes.insert("websockets".into(), "true".into());
    let day = Some(Duration::from_secs(24 * 3600));
    let cases = [
        ("rejected upgrade", Some(SESSION), (429, day, true), 1),
        ("no execution session", None, (500, None, false), 0),
    ];
    for (name, session, (status, retry_after, answered), dialed) in cases {
        upgrades.store(0, std::sync::atomic::Ordering::SeqCst);
        let streams = Streams::new();
        let exchange = Exchange::new(credential.clone(), MODEL, "/v1/responses");
        let executor = XaiExecutor::with_client(wreq::Client::new());
        let body = request(json!([user("hi")]));
        let (started, _request) = start_in(&streams, &exchange, &executor, &body, session).await;
        let error = started.err().unwrap_or_else(|| panic!("{name}: the turn started"));
        assert_eq!((error.status, error.retry_after), (status, retry_after), "{name}");
        assert_eq!(!error.headers.is_empty(), answered, "{name}: upstream answered");
        if !answered {
            assert_eq!(error.scope, FailureScope::Request, "{name}");
        }
        assert_eq!(upgrades.load(std::sync::atomic::Ordering::SeqCst), dialed, "{name}");
    }
    server.abort();
}

/// A failed dial names the socket URL without the base URL's query key, in the returned
/// error and in the capture.
#[tokio::test]
async fn a_failed_dial_never_names_the_query_key() {
    const SECRET: &str = "sk-review-secret";
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap().to_string();
    drop(closed);
    let mut credential = crate::support::credential("xai", &format!("http://{addr}/?api_key={SECRET}"), TOKEN);
    credential.attributes.insert("websockets".into(), "true".into());
    let (captured, usage) = Captured::sink();
    let streams = Streams::new();
    let mut exchange = Exchange::new(credential, MODEL, "/v1/responses");
    exchange.usage = usage;
    let executor = XaiExecutor::with_client(wreq::Client::new());
    let (started, _request) = start(&streams, &exchange, &executor, &request(json!([user("hi")]))).await;
    let error = started.err().expect("a dial to a closed port fails");
    let body = String::from_utf8_lossy(&error.body).into_owned();
    assert!(
        body.contains(&format!(
            "dial failed: error sending request for uri (http://{addr}/?api_key=***"
        )),
        "{body}"
    );
    let captured: Vec<_> = captured
        .lines()
        .into_iter()
        .filter(|l| l.starts_with("error "))
        .collect();
    assert_eq!(captured.len(), 1, "{captured:?}");
    assert!(captured[0].starts_with("error dial: "), "{captured:?}");
    assert!(!format!("{body} {captured:?}").contains(SECRET));
}
