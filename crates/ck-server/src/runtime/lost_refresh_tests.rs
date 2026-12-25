//! A Codex refresh whose answer is lost after the provider rotated the token: the spent
//! token is not sent again while the login works, and the dead login ends refused.

use std::sync::{Arc, Mutex};

use chrono::TimeDelta;
use ck_provider::credential::Credential;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::par_refresh_harness::*;
use crate::Runtime;

const ID: &str = "codex.json";

#[derive(Clone, Copy)]
enum First {
    /// Rotates the token, then closes the connection without an answer.
    Lost,
    /// Rotates the token, then answers 500.
    Failed,
    /// Answers 503 without taking the grant.
    Down,
}

/// A loopback token endpoint that takes each refresh token once; `first` decides how it
/// answers the first request. Returns its base URL and the refresh tokens it received.
async fn rotating(first: First) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = sent.clone();
    tokio::spawn(async move {
        let mut spent = Vec::new();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let token = loop {
                let mut part = [0; 4096];
                let n = socket.read(&mut part).await.unwrap();
                request.extend_from_slice(&part[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap_or_default();
                let length = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ")?.parse().ok());
                if n == 0 || length == Some(body.len()) {
                    break url::form_urlencoded::parse(body.as_bytes())
                        .find(|(k, _)| k == "refresh_token")
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default();
                }
            };
            let initial = {
                let mut sent = seen.lock().unwrap();
                sent.push(token.clone());
                sent.len() == 1
            };
            let (status, body) = match first {
                First::Down if initial => ("503 Service Unavailable", "{}"),
                _ if spent.contains(&token) => ("400 Bad Request", r#"{"error":{"code":"refresh_token_reused"}}"#),
                _ => {
                    spent.push(token);
                    match first {
                        First::Lost if initial => continue,
                        First::Failed if initial => ("500 Internal Server Error", "{}"),
                        _ => (
                            "200 OK",
                            r#"{"access_token":"at-refreshed","refresh_token":"rt-refreshed","scope":"openid chatgpt.tokens.use.direct","expires_in":864000}"#,
                        ),
                    }
                }
            };
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (base, sent)
}

/// A login whose partition in use (`siwc` or the outer one) expires in `left`.
async fn login(siwc: bool, left: TimeDelta) -> Disk {
    let far = TimeDelta::days(30);
    let (outer, inner) = if siwc { (far, left) } else { (left, far) };
    let mut file = codex_file(("A", outer), ("A", "oaiapp_x", inner));
    file["use_siwc"] = Value::Bool(siwc);
    Disk::new(&[(ID, &file)]).await
}

fn current(rt: &Runtime) -> Arc<Credential> {
    rt.store.get(ID).unwrap()
}

fn due(rt: &Runtime) -> bool {
    rt.executors.needs_prepare(&current(rt), &rt.config())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_never_resends_the_token_of_a_working_login() {
    for siwc in [false, true] {
        for first in [First::Lost, First::Failed] {
            let f = login(siwc, TimeDelta::minutes(4)).await;
            let (base, sent) = rotating(first).await;
            let rt = runtime_over(f.backend.clone(), &base);
            assert!(due(&rt));
            let (a, b) = tokio::join!(prepare(&rt, ID), prepare(&rt, ID));
            a.unwrap();
            b.unwrap();
            assert!(!due(&rt), "a token in doubt is due while the login works");
            prepare(&rt, ID).await.unwrap();
            assert_eq!(sent.lock().unwrap().len(), 1, "siwc: {siwc}");
            assert!(rt.store.can_dispatch(&current(&rt)));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_login_ends_refused_once_its_access_token_expired() {
    for siwc in [false, true] {
        let f = login(siwc, TimeDelta::minutes(-1)).await;
        let (base, sent) = rotating(First::Lost).await;
        let rt = runtime_over(f.backend.clone(), &base);
        let error = prepare(&rt, ID).await.unwrap_err();
        assert_eq!(error.status, 502);
        assert_eq!(sent.lock().unwrap().len(), 1, "siwc: {siwc}");
        assert!(!rt.store.tokens_rejected(&current(&rt)), "the outcome is unknown");
        assert!(!format!("{error:?}").contains("ref-A"));

        // A later attempt, past the five minutes a failure is kept.
        let rt = runtime_over(f.backend.clone(), &base);
        assert_eq!(prepare(&rt, ID).await.unwrap_err().status, 401);
        assert_eq!(sent.lock().unwrap().len(), 2);
        assert!(rt.store.tokens_rejected(&current(&rt)), "sign in again");
        assert_eq!(prepare(&rt, ID).await.unwrap_err().status, 401);
        assert_eq!(sent.lock().unwrap().len(), 2, "a refused token was sent again");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_whose_token_was_not_taken_recovers() {
    let f = login(false, TimeDelta::minutes(-1)).await;
    let (base, sent) = rotating(First::Down).await;
    let rt = runtime_over(f.backend.clone(), &base);
    assert_eq!(prepare(&rt, ID).await.unwrap_err().status, 502);
    assert_eq!(sent.lock().unwrap().len(), 1);
    let rt = runtime_over(f.backend.clone(), &base);
    prepare(&rt, ID).await.unwrap();
    assert_eq!(current(&rt).str("refresh_token"), Some("rt-refreshed"));
}
