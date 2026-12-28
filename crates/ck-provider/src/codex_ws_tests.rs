//! Upstream WebSocket errors and URL comparisons.
//! The transport's turns are covered by `crates/ck-translate/tests/exec_codex/socket.rs`.

use super::*;
use serde_json::Value;

#[test]
fn error_frames_match_expected_outcomes() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../tests/fixtures/codex_ws_errors.json")).expect("fixture");
    assert_eq!(cases.len(), 15);
    for case in &cases {
        let payload = case["payload"].as_str().unwrap();
        let cooling = case["model_level_cooling"].as_bool().unwrap_or(false);
        let got = ws_error(payload, cooling);
        if !case["matched"].as_bool().unwrap() {
            assert!(got.is_none(), "{payload}");
            continue;
        }
        let got = got.unwrap_or_else(|| panic!("{payload}: not classified"));
        assert_eq!(u64::from(got.status), case["status"].as_u64().unwrap(), "{payload}");
        assert_eq!(
            String::from_utf8_lossy(&got.body),
            case["message"].as_str().unwrap(),
            "{payload}"
        );
        assert_eq!(
            got.retry_after.map(|d| d.as_millis() as i64),
            case["retry_after_ms"].as_i64(),
            "{payload}"
        );
        let credential_scoped = case["credential_scoped"].as_bool().unwrap_or(false);
        assert_eq!(
            got.scope == FailureScope::Credential && response::is_usage_limit(&String::from_utf8_lossy(&got.body)),
            credential_scoped,
            "{payload}: credential-wide usage limit"
        );
        let mut headers: Vec<(String, String)> = got
            .headers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        let mut want: Vec<(String, String)> = case["headers"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str().unwrap().to_owned()))
            .collect();
        want.sort();
        assert_eq!(headers, want, "{payload}");
    }
}

#[test]
fn fixed_path_reads_classify_nested_errors_and_keep_header_bytes() {
    let payload = r#"{"type":"error","status":"429","headers":{"sample":1e1},"error":{"message":"quota"},"error":{"code":"websocket_connection_limit_reached"}}"#;
    let error = ws_error(payload, false).unwrap();
    assert_eq!(error.status, 429);
    assert_eq!(error.headers["sample"], "1e1");
    assert_eq!(error.retry_after, Some(std::time::Duration::ZERO));
}

/// `buildCodexResponsesWebsocketURL` answers, recorded from Go v8.0.35 with the inputs of `url.Parse` and
/// `URL.String()`.
#[test]
fn ws_url_follows_go() {
    let cases: Value = serde_json::from_str(include_str!("../tests/fixtures/go_url_string.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let input = case["in"].as_str().unwrap();
        let want = &case["codex_ws"];
        match ws_url(input) {
            Ok(got) => assert_eq!(Some(got.as_str()), want["out"].as_str(), "{input}"),
            Err(e) => {
                assert_eq!(
                    String::from_utf8_lossy(&e.body),
                    want["err"].as_str().unwrap(),
                    "{input}"
                );
                // A plain Go error before dialing: no status, no retry round, and the
                // model cools for the credential.
                assert_eq!((e.status, e.scope), (0, crate::exec::FailureScope::Model), "{input}");
            }
        }
    }
}

/// The `error` frames that carry a status.
#[test]
fn quota_and_turn_limit_frames_are_429() {
    let spent = r#"{"type":"error","status":400,"error":{"code":"insufficient_quota","resets_in_seconds":60}}"#;
    let got = ws_error(spent, true).expect("classified");
    assert_eq!((got.status, got.scope), (429, FailureScope::Credential));
    assert_eq!(got.retry_after, Some(Duration::from_secs(60)));
    for payload in [
        r#"{"type":"error","status":429,"headers":{"retry-after":"30"},"error":{"code":"turn_rate_limit_exceeded"}}"#,
        r#"{"type":"error","status":503,"error":{"code":"turn_rate_limit_exceeded","headers":{"Retry-After":30}}}"#,
        r#"{"type":"error","status":429,"body":{"headers":{"retry-after":"30"},"error":{"code":"turn_rate_limit_exceeded"}}}"#,
        r#"{"type":"error","status":429,"body":{"headers":{"retry-after":"30"},"error":{"code":"rate_limit_exceeded"}}}"#,
    ] {
        let got = ws_error(payload, false).expect("classified");
        assert_eq!((got.status, got.scope), (429, FailureScope::Model), "{payload}");
        let wait = got.retry_after.expect("retry hint");
        assert!((29..=30).contains(&wait.as_secs()), "{payload}: {wait:?}");
    }
}

/// A frame may name its limit at the top level, without an `error` object.
#[test]
fn top_level_limit_frames_keep_their_code_and_hint() {
    for payload in [
        r#"{"type":"error","status":400,"code":"insufficient_quota","resets_in_seconds":60}"#,
        r#"{"type":"error","status":429,"error_type":"usage_limit_reached","resets_in_seconds":60}"#,
    ] {
        let got = ws_error(payload, false).expect("classified");
        assert_eq!((got.status, got.scope), (429, FailureScope::Credential), "{payload}");
        assert_eq!(got.retry_after, Some(Duration::from_secs(60)), "{payload}");
    }
    let limited = r#"{"type":"error","status":400,"code":"turn_rate_limit_exceeded","headers":{"retry-after":"30"}}"#;
    let got = ws_error(limited, false).expect("classified");
    assert_eq!((got.status, got.scope), (429, FailureScope::Model));
    let wait = got.retry_after.expect("retry hint");
    assert!((29..=30).contains(&wait.as_secs()), "{wait:?}");
}

#[test]
fn a_frames_error_headers_stay_out_of_the_body() {
    let secret = r#"{"code":"x","message":"m","headers":{"Authorization":"Bearer fixture"}}"#;
    for payload in [
        format!(r#"{{"type":"error","status":400,"error":{secret}}}"#),
        format!(r#"{{"type":"error","status":400,"body":{{"error":{secret}}}}}"#),
    ] {
        let got = ws_error(&payload, false).expect("classified");
        let body = String::from_utf8_lossy(&got.body);
        assert!(!body.contains("fixture") && !body.contains("headers"), "{body}");
    }
}

fn target(url: String) -> Target {
    Target {
        credential: "fixture".into(),
        account: AccountId::of(&Credential::relay_session("fixture")),
        url,
        proxy: Proxy::parse(""),
        setting: String::new(),
        global: String::new(),
        inherited: true,
        accepts_done: false,
    }
}

/// Removing a credential while the upstream still holds its handshake refuses and closes the
/// socket; removing another one leaves it alone.
#[tokio::test]
async fn a_credential_removed_during_the_handshake_gets_no_socket() {
    use axum::extract::ws::{WebSocket as Peer, WebSocketUpgrade};
    use tokio::sync::Notify;
    for (removed, opens) in [("fixture", false), ("other", true)] {
        let [asked, release, closed] = [(); 3].map(|()| Arc::new(Notify::new()));
        let gates = (asked.clone(), release.clone(), closed.clone());
        let app = axum::Router::new().fallback(move |upgrade: WebSocketUpgrade| {
            let (asked, release, closed) = gates.clone();
            async move {
                asked.notify_one();
                release.notified().await;
                upgrade.on_upgrade(move |mut ws: Peer| async move {
                    while let Some(Ok(_)) = ws.recv().await {}
                    closed.notify_one();
                })
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = target(format!("ws://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let executor = CodexExecutor::new().unwrap();
        let session = executor.ws.session("s");
        let headers = HeaderMap::new();
        let remove = async {
            asked.notified().await;
            executor.ws.close_credential(removed);
            release.notify_one();
        };
        let (dialed, ()) = tokio::join!(executor.ensure(&session, &target, &headers, "m", false, None), remove);
        assert_eq!(dialed.is_ok(), opens, "{removed}");
        assert_eq!(session.current().is_some(), opens, "{removed}");
        if !opens {
            tokio::time::timeout(Duration::from_secs(5), closed.notified())
                .await
                .expect("the refused socket closes");
        }
    }
}

/// The read deadline of the socket a turn uses, with 400 ms in place of 300 s.
mod deadline {
    use super::*;
    use axum::extract::ws::{Message as Down, WebSocket as Peer, WebSocketUpgrade};
    use tokio::time::sleep;

    const IDLE: Duration = Duration::from_millis(400);
    const BEAT: Duration = Duration::from_millis(100);

    /// Answers the client's one frame as it names.
    async fn peer(mut ws: Peer) {
        let Some(Ok(Down::Text(frame))) = ws.recv().await else {
            return;
        };
        match frame.as_str() {
            "beat" => {
                for _ in 0..8 {
                    sleep(BEAT).await;
                    let _ = ws.send(Down::Ping(Default::default())).await;
                }
            }
            "late" => sleep(Duration::from_millis(250)).await,
            "done" => loop {
                sleep(BEAT).await;
                if ws.send(Down::Ping(Default::default())).await.is_err() {
                    return;
                }
            },
            _ => std::future::pending().await,
        }
        let _ = ws.send(Down::Text("answer".into())).await;
        std::future::pending::<()>().await;
    }

    async fn socket() -> (CodexExecutor, Arc<Session>, Arc<Upstream>) {
        let app = axum::Router::new().fallback(|upgrade: WebSocketUpgrade| async { upgrade.on_upgrade(peer) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut executor = CodexExecutor::new().unwrap();
        Arc::get_mut(&mut executor.ws).unwrap().idle = IDLE;
        let target = target(url);
        let session = executor.ws.session("s");
        let (conn, _) = executor
            .ensure(&session, &target, &HeaderMap::new(), "m", false, None)
            .await
            .unwrap();
        (executor, session, conn)
    }

    /// Starts a turn as `turns` does and returns what it reads first.
    async fn turn(conn: &Arc<Upstream>, frame: &str) -> Result<String, String> {
        let mut reads = conn.activate();
        conn.link.lock().unwrap().awaiting = true;
        conn.send(frame.to_owned()).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(5), reads.recv())
            .await
            .expect("bounded")
        {
            Some(Read::Text(text)) => Ok(text),
            Some(Read::Failed(error)) => Err(String::from_utf8_lossy(&error.body).into_owned()),
            None => Err("closed".into()),
        }
    }

    #[tokio::test]
    async fn heartbeats_keep_a_turn_in_flight() {
        let (_executor, _session, conn) = socket().await;
        assert_eq!(turn(&conn, "beat").await.as_deref(), Ok("answer"));
    }

    #[tokio::test]
    async fn a_turn_on_a_reused_socket_gets_the_whole_wait() {
        let (_executor, _session, conn) = socket().await;
        sleep(Duration::from_millis(300)).await;
        assert_eq!(turn(&conn, "late").await.as_deref(), Ok("answer"));
    }

    #[tokio::test]
    async fn a_silent_peer_ends_the_turn() {
        let (_executor, _session, conn) = socket().await;
        let error = turn(&conn, "silent").await.unwrap_err();
        assert!(error.contains("read idle timeout"), "{error}");
    }

    #[tokio::test]
    async fn heartbeats_do_not_keep_a_pooled_socket() {
        let (_executor, session, conn) = socket().await;
        conn.send("done".to_owned()).await.unwrap();
        sleep(IDLE * 3).await;
        assert!(session.current().is_none());
    }
}
