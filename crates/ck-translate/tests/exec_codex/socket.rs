//! A Responses WebSocket turn on Codex's upstream socket (`session::Turns`) against a loopback
//! Codex backend: one `response.create` per turn with the expanded history, the Codex frame
//! and handshake, socket failures, quota capture, and cancellation.

use std::sync::Arc;

use ck_provider::credential::{AccountId, Credential};
use ck_provider::exec::{CaptureSink, FailureScope, UsageSink};
use ck_provider::exec_session::CancelTurn;
use ck_stream::Terminal;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::codex_socket::*;
use crate::common::*;
use crate::support::{Exchange, Streams};

/// Every turn sends its request once, holding the expanded history and never a
/// `previous_response_id`: as one `response.create` on the connection's one socket or, when the
/// upstream refuses the upgrade with 426, as one streamed HTTP request with no socket control
/// (the official client's fallback). Each turn's response reaches its own stream.
#[tokio::test]
async fn every_turn_sends_its_expanded_history_once() {
    let assistant =
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]});
    let turns = [
        (request(json!([user("first")])), "resp_1", vec!["first"]),
        (
            json!({"model": "client-model", "previous_response_id": "resp_1", "input": [user("first"), assistant, user("second")]}).to_string(),
            "resp_2",
            vec!["first", "hello", "second"],
        ),
    ];
    // (the upstream refuses upgrades, upgrades it sees)
    for (refused, upgrades) in [(false, 1), (true, 2)] {
        let upstream = CodexSocket::start([act(answer("resp_1", 3)), act(answer("resp_2", 4))]).await;
        if refused {
            upstream.refuse_upgrades();
        }
        let (streams, executor) = (Streams::new(), executor());
        let exchange = Exchange::new(upstream.api_key(), MODEL, "/v1/responses");
        for (body, id, _) in &turns {
            let (turn, response, _request) = start(&streams, &exchange, &executor, body).await;
            let (upstream, control) = turn.expect("the turn starts");
            assert_eq!(control.is_none(), refused);
            let (outcome, published) = produce(&streams, upstream, response).await;
            outcome.unwrap();
            assert_eq!(published.terminal, Some(Terminal::Done));
            assert!(text(&published).contains(id), "{}", text(&published));
        }
        let (sent, other) = if refused {
            (upstream.posted(), upstream.sent())
        } else {
            (upstream.sent(), upstream.posted())
        };
        assert_eq!(sent.len(), 2, "one request per turn, refused {refused}");
        assert!(other.is_empty(), "{other:?}");
        for (frame, (_, _, history)) in sent.iter().zip(&turns) {
            assert_eq!(frame.get("type").is_none(), refused, "{frame}");
            assert!(frame.get("previous_response_id").is_none(), "{frame}");
            let texts: Vec<_> = frame["input"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["content"][0]["text"].as_str().unwrap_or_default())
                .collect();
            assert_eq!(&texts, history, "{frame}");
        }
        assert_eq!(upstream.upgrades().len(), upgrades, "refused {refused}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    ApiKey,
    OAuth,
    Siwc,
}

impl Kind {
    fn of(self, upstream: &CodexSocket) -> Credential {
        match self {
            Self::ApiKey => upstream.api_key(),
            Self::OAuth => upstream.oauth(),
            Self::Siwc => upstream.siwc(),
        }
    }
}

/// A turn's handshake carries Codex's OAuth identity for an OAuth credential and
/// `User-Agent: cooker` for an API key; its frame follows the Sign in with ChatGPT
/// WebSocket rules for such a credential.
#[tokio::test]
async fn a_turn_sends_the_codex_frame_and_handshake() {
    let body = request(json!([user("hi")]));
    for kind in [Kind::ApiKey, Kind::OAuth, Kind::Siwc] {
        let oauth = kind == Kind::OAuth;
        let upstream = CodexSocket::start([act(answer("resp_1", 3))]).await;
        let credential = kind.of(&upstream);
        let mut exchange = Exchange::new(credential, MODEL, "/v1/responses");
        for (name, value) in [("version", "0.50.0"), ("x-client-request-id", "req-1")] {
            exchange.headers.insert(name, http::HeaderValue::from_static(value));
        }
        let streams = Streams::new();
        let (turn, response, _request) = start(&streams, &exchange, &executor(), &body).await;
        produce(&streams, turn.unwrap().0, response).await.0.unwrap();

        let frames = upstream.sent();
        assert_eq!(frames.len(), 1, "{kind:?}");
        // The Sign in with ChatGPT WebSocket rules drop `stream`.
        assert_eq!(frames[0].get("stream").is_none(), kind == Kind::Siwc, "{kind:?}");
        assert_eq!(
            frames[0]["tools"],
            if oauth {
                json!([{"type":"image_generation","output_format":"png"}])
            } else {
                Value::Null
            },
            "{kind:?}"
        );
        let upgrades: Vec<_> = upstream.upgrades().iter().map(handshake).collect();
        let [new] = <[_; 1]>::try_from(upgrades).unwrap();
        let header = |name: &str| new.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        match kind {
            Kind::OAuth => {
                assert_eq!(header("authorization"), Some("Bearer oauth-token"));
                assert_eq!(header("chatgpt-account-id"), Some("acct-1"));
                assert_eq!(header("originator"), Some("codex-tui"));
                assert!(
                    header("user-agent").is_some_and(|ua| ua.starts_with("codex-tui/")),
                    "{new:?}"
                );
                assert_eq!(header("openai-beta"), Some("responses_websockets=2026-02-06"));
            }
            Kind::ApiKey => {
                assert_eq!(header("authorization"), Some("Bearer sk-up"));
                assert_eq!(header("user-agent"), Some("cooker"));
            }
            Kind::Siwc => assert_eq!(header("authorization"), Some("Bearer siwc-at")),
        }
        assert!(oauth || header("chatgpt-account-id").is_none(), "{kind:?}");
    }
}

#[tokio::test]
async fn websocket_effort_overrides_are_normalized_before_send() {
    for (kind, rule, expected) in [
        (Kind::OAuth, "persistent", Some("max")),
        (Kind::Siwc, "bogus", None),
        (Kind::ApiKey, "none", Some("low")),
    ] {
        let upstream = CodexSocket::start([act(answer("resp_1", 3))]).await;
        let mut exchange = Exchange::new(kind.of(&upstream), "gpt-6.2-sol(high)", "/v1/responses");
        exchange.cfg = ck_config::Config::parse(&format!(
            "requests:\n  payload:\n    override:\n      - models: [{{name: gpt-6.2-sol}}]\n        params: {{reasoning.effort: '{rule}'}}\n"
        )).unwrap();
        let mut body = json!({"model": "alias(high)", "input": [user("hi")], "reasoning": {"summary": "auto"}});
        body["reasoning"]["effort"] = "minimal".into();
        let streams = Streams::new();
        let executor = executor();
        let (turn, response, _request) = start(&streams, &exchange, &executor, &body.to_string()).await;
        produce(&streams, turn.unwrap().0, response).await.0.unwrap();
        let frames = upstream.sent();
        assert_eq!(frames[0]["reasoning"]["effort"].as_str(), expected, "{kind:?}");
        assert_eq!(frames[0]["reasoning"]["summary"], "auto");
    }
}

/// The upgrade's headers without those each dial picks anew.
fn handshake(headers: &http::HeaderMap) -> Vec<(String, String)> {
    let mut pairs: Vec<_> = headers
        .iter()
        .filter(|(name, _)| *name != "sec-websocket-key")
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
        .collect();
    pairs.sort();
    pairs
}

/// Turn facts and received frames reach capture, and quota signals reach the snapshots.
#[tokio::test]
async fn a_turn_reports_request_facts_quota_and_capture() {
    let limits = r#"{"type":"codex.rate_limits","rate_limits":{"allowed":true,"primary":{"used_percent":12.5,"window_minutes":300}}}"#;
    let mut events = answer("resp_1", 3);
    events.insert(1, limits.to_owned());
    // (headers of the 101 answer, the answer's frames)
    let rows = [
        (vec![("x-codex-primary-used-percent", "97")], answer("resp_1", 3)),
        (vec![], events),
    ];
    for (handshake, frames) in rows {
        let received = frames.len();
        let upstream = CodexSocket::start([act(frames)]).await;
        upstream.answer_upgrades(handshake);
        let (streams, executor) = (Streams::new(), executor());
        let mut exchange = Exchange::new(upstream.api_key(), MODEL, "/v1/responses");
        let observed = Arc::new(crate::usage::Observed::default());
        exchange.usage = UsageSink::new(observed.clone()).with_capture(CaptureSink::new(observed.clone()));
        let (turn, response, _request) = start(&streams, &exchange, &executor, &request(json!([user("hi")]))).await;
        let (body, Some(_cancel)) = turn.unwrap() else {
            panic!("the turn runs on the socket")
        };
        produce(&streams, body, response).await.0.unwrap();
        let calls = observed.calls();
        assert!(calls.iter().any(|c| c.starts_with("request Codex {")), "{calls:?}");
        for call in [&format!("upstream_model {MODEL}"), "round_trip_started", "first_byte"] {
            assert!(calls.iter().any(|c| c == call), "{call} missing from {calls:?}");
        }
        assert!(!calls.iter().any(|c| c.starts_with("response_")), "{calls:?}");
        // The create, the handshake, and each frame received.
        let captured = calls.iter().filter(|c| *c == "capture other").count();
        assert_eq!(captured, received + 2, "{calls:?}");
        let quota = executor.quota().snapshot(&AccountId::of(&exchange.credential));
        assert!(quota.is_some(), "the quota reaches the snapshots");
    }
}

/// A turn needs its connection: without an execution session it fails before dialing.
#[tokio::test]
async fn a_turn_without_its_connection_fails_before_dialing() {
    let upstream = CodexSocket::start([]).await;
    let (streams, executor) = (Streams::new(), executor());
    let exchange = Exchange::new(upstream.api_key(), MODEL, "/v1/responses");
    let (turn, _response, _request) =
        start_on(None, &streams, &exchange, &executor, &request(json!([user("hi")]))).await;
    let error = turn.err().expect("the turn fails");
    assert_eq!((error.status, error.scope), (500, FailureScope::Request), "{error}");
    assert!(upstream.upgrades().is_empty());
}

/// An error frame, failed response or socket loss fails the turn's attempt. Each turn
/// dials and sends once, and the next turn dials a new socket.
#[tokio::test]
async fn error_frames_and_socket_loss_fail_the_attempt() {
    let fixture: Vec<Value> = serde_json::from_str(include_str!("../fixtures/codex_ws_errors.json")).unwrap();
    // Frames left to the event rules are upstream failures without details.
    let mut rows: Vec<_> = fixture
        .iter()
        .filter(|case| case["model_level_cooling"] != true)
        .map(|case| {
            let frame = act(vec![case["payload"].as_str().unwrap().to_owned()]);
            if case["matched"] != true {
                return (frame, 502, None, None);
            }
            let status = u16::try_from(case["status"].as_u64().unwrap()).unwrap();
            let scope = (case["credential_scoped"] == true).then_some(FailureScope::Credential);
            let body = case["message"].as_str().unwrap().to_owned();
            (frame, status, scope, Some((body, case["retry_after_ms"].as_i64())))
        })
        .collect();
    assert_eq!(rows.len(), 14, "every fixture frame without model-level cooling");
    let failed = r#"{"type":"response.failed","response":{"id":"r1","status":"failed","error":{"code":"not_found","message":"gone"}}}"#;
    let loss = |end| act(vec![created("r1")]).then(end);
    rows.extend([
        (act(vec![created("r1"), failed.to_owned()]), 404, None, None),
        (loss(End::Close(1011)), 502, Some(FailureScope::Transport), None),
        (loss(End::Drop), 502, Some(FailureScope::Transport), None),
        (loss(End::Binary), 502, Some(FailureScope::Transport), None),
        (loss(End::Close(1009)), 413, Some(FailureScope::Request), None),
    ]);
    let upstream = CodexSocket::start(rows.iter().map(|row| row.0.clone())).await;
    let (streams, executor) = (Streams::new(), executor());
    let exchange = Exchange::new(upstream.api_key(), MODEL, "/v1/responses");
    let body = request(json!([user("hi")]));
    for (i, (_, status, scope, details)) in rows.iter().enumerate() {
        let (turn, response, _request) = start(&streams, &exchange, &executor, &body).await;
        let (outcome, _) = produce(&streams, turn.expect("the turn starts").0, response).await;
        let error = outcome.expect_err("the attempt fails");
        assert_eq!(error.status, *status, "row {i}: {error}");
        if let Some(scope) = scope {
            assert_eq!(error.scope, *scope, "row {i}: {error}");
        }
        if let Some((message, retry)) = details {
            assert_eq!(String::from_utf8_lossy(&error.body), *message, "row {i}");
            assert_eq!(error.retry_after.map(|d| d.as_millis() as i64), *retry, "row {i}");
        }
        assert_eq!(
            (upstream.frames().len(), upstream.upgrades().len()),
            (i + 1, i + 1),
            "row {i}"
        );
    }
}

/// How a test ends a turn while its response may be in flight.
#[derive(Debug, Clone, Copy)]
enum Ending {
    Cancel,
    DropBody,
}

/// Cancel sends `response.interrupt` for the response in flight and close then ends the socket;
/// before `response.created` nothing is sent. A body dropped in flight closes it too. A turn whose
/// response finished leaves the socket to the next turn.
#[tokio::test]
async fn ending_a_turn_in_flight_closes_its_socket() {
    const INTERRUPT: &str = r#"{"type":"response.interrupt","response_id":"r1","mode":"discard_partial_items"}"#;
    // (frames before the ending, read until, ending, frame sent after, socket closed)
    let rows = [
        (vec![], 0, Ending::Cancel, None, true),
        (vec![created("r1")], 1, Ending::Cancel, Some(INTERRUPT), true),
        (vec![created("r1")], 1, Ending::DropBody, None, true),
        (answer("r1", 3), usize::MAX, Ending::Cancel, None, false),
    ];
    for (send, read, ending, after, closed) in rows {
        let mut acts = vec![act(send)];
        acts.extend(after.map(|_| Act::default()));
        acts.push(act(answer("r2", 3)));
        let upstream = CodexSocket::start(acts).await;
        let (streams, executor) = (Streams::new(), executor());
        let exchange = Exchange::new(upstream.api_key(), MODEL, "/v1/responses");
        let body = request(json!([user("hi")]));
        let (turn, _response, _request) = start(&streams, &exchange, &executor, &body).await;
        let (upstream_body, Some(control)) = turn.unwrap() else {
            panic!("the turn runs on the socket")
        };
        upstream.received(1).await;
        let mut frames = upstream_body.body;
        for _ in 0..read {
            match tokio::time::timeout(WAIT, frames.next()).await.unwrap() {
                Some(chunk) => drop(chunk.unwrap()),
                None => break,
            }
        }
        // A cancelled turn closes its socket while the body is still held.
        let held = match ending {
            Ending::Cancel => {
                control.cancel().await;
                control.close();
                Some(frames)
            }
            Ending::DropBody => {
                drop((control, frames));
                None
            }
        };
        if let Some(after) = after {
            upstream.received(2).await;
            assert_eq!(upstream.frames()[1], after, "{ending:?}");
        }
        if closed {
            upstream.ended(1).await;
        }
        // The turn holds the connection until its body goes too.
        drop(held);
        let (turn, response, _request) = start(&streams, &exchange, &executor, &body).await;
        produce(&streams, turn.unwrap().0, response).await.0.unwrap();
        let dials = if closed { 2 } else { 1 };
        assert_eq!(upstream.upgrades().len(), dials, "{ending:?} after {read:?}");
        assert_eq!(upstream.frames().len(), 2 + usize::from(after.is_some()), "{ending:?}");
    }
}

#[tokio::test]
async fn cancellation_before_created_waits_for_the_response_id_and_drains_usage() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let mut answer = answer("r1", 37);
    let created = answer.remove(0);
    let upstream = CodexSocket::start([act(vec![created]).then(End::Wait(ready.clone())), act(answer)]).await;
    let (streams, executor) = (Streams::new(), executor());
    let exchange = Exchange::new(upstream.api_key(), MODEL, "/v1/responses");
    let (turn, response, _request) = start(&streams, &exchange, &executor, &request(json!([user("hi")]))).await;
    let (body, Some(cancel)) = turn.unwrap() else {
        panic!("the turn runs on the socket")
    };
    upstream.received(1).await;
    cancel.cancel().await;
    ready.notify_one();
    upstream.received(2).await;
    assert_eq!(
        upstream.frames()[1],
        r#"{"type":"response.interrupt","response_id":"r1","mode":"discard_partial_items"}"#
    );
    let (result, published) = produce(&streams, body, response).await;
    result.unwrap();
    assert!(text(&published).contains("37"));
    cancel.close();
}
