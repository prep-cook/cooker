//! What a sign-in leaves in the logs and in the request records.

use std::io::Write;
use std::sync::Mutex;

use super::*;

#[derive(Clone, Default)]
pub(super) struct Log(pub(super) Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Every file below `dir`, one after the other. A record that is being written may move.
fn files_below(dir: &Path, into: &mut Vec<u8>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_below(&path, into);
        } else {
            into.extend(std::fs::read(path).unwrap_or_default());
        }
    }
}

impl Served {
    /// The request records, after a chat sent now is in them.
    async fn recorded(&self) -> Vec<u8> {
        let chat = json!({"model": "up-model", "messages": [{"role": "user", "content": "hello"}]}).to_string();
        let key = Some("fake-client");
        self.send("127.0.0.1", Method::POST, "/v1/chat/completions", key, &chat)
            .await;
        let mut written = Vec::new();
        for _ in 0..500 {
            written.clear();
            files_below(&self.home().join("observations"), &mut written);
            if String::from_utf8_lossy(&written).contains("/v1/chat/completions") {
                return written;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the chat is not in the request records")
    }
}

/// What is written to `Log` on this thread, whatever its level, until the guard is dropped.
pub(super) fn logged() -> (Log, (tracing::subscriber::DefaultGuard, tracing::Dispatch)) {
    // With one subscriber alive, a callsite first reached by another test is cached as off.
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (log, (tracing::subscriber::set_default(subscriber), second))
}

/// A whole sign-in by each callback and refused callbacks leave no code, state, client id or
/// token in a log line or in a request record.
#[tokio::test]
async fn no_secret_of_a_sign_in_reaches_a_log_or_a_request_record() {
    // This thread runs the server, the logins and the provider.
    let (log, _guard) = logged();
    let provider = Provider::new().await;
    provider.release.add_permits(8);
    let server = with_provider(&provider.base);
    let mut secrets = vec![
        "planted-code".to_owned(),
        "planted-client".to_owned(),
        "fake-access-token".to_owned(),
        "fake-refresh-token".to_owned(),
        ID_TOKEN.to_owned(),
    ];
    let mut paths = Vec::new();
    for way in ["paste", "get", "post", "provider"] {
        let started = server.start("codex").await;
        let query = format!("state={}&code=planted-code&client_id=planted-client", started.state);
        let status = match way {
            "paste" => {
                let paste = format!("{}/callback", started.path);
                let body = pasted(&started.state, "code=planted-code");
                server.keyed(Method::POST, &paste, &body).await.0
            }
            "get" => server.open(Method::GET, &format!("{CALLBACK}?{query}"), "").await.0,
            "post" => {
                let body = json!({"state": started.state, "code": "planted-code"}).to_string();
                server.open(Method::POST, CALLBACK, &body).await.0
            }
            // The address registered with the provider.
            _ => {
                server
                    .open(Method::GET, &format!("/codex/callback?{query}"), "")
                    .await
                    .0
            }
        };
        assert_eq!(status, 200, "{way}");
        let ended = server.ended(&started.path).await;
        assert_eq!(ended["status"], "completed", "{way}: {ended}");
        assert!(!ended.to_string().contains(&started.state), "{way}: {ended}");
        // The state is spent.
        let again = format!("{CALLBACK}?{query}");
        assert_eq!(server.open(Method::GET, &again, "").await.0, 404);
        // A bare value with its padding, which a masked query would show as a name.
        let bare = format!("{CALLBACK}?planted-code==&{}==", started.state);
        assert_eq!(server.open(Method::GET, &bare, "").await.0, 400);
        // A callback address without a route.
        let unrouted = format!("/nobody/callback?{query}");
        assert_eq!(server.open(Method::GET, &unrouted, "").await.0, 404);
        // Not a parameter of these: refused, and still not repeated.
        let odd = format!("{}?{query}", started.path);
        assert_eq!(server.keyed(Method::GET, &odd, "").await.0, 400);
        secrets.push(started.state);
        paths.push(started.path);
    }

    let mut written = server.recorded().await;
    written.extend_from_slice(&log.0.lock().unwrap());
    let written = String::from_utf8_lossy(&written);
    for path in &paths {
        assert!(written.contains(path.as_str()), "the access log names {path}");
    }
    for secret in secrets {
        assert!(!written.contains(&secret), "{secret} is written down");
    }
}

/// The error line of a login that panics names the sign-in by its id.
#[tokio::test]
async fn a_panicking_sign_in_is_logged_by_its_id() {
    let (log, _guard) = logged();
    let provider = Provider::new().await;
    provider.release.add_permits(1);
    let server = serving(&provider.base, true);
    let started = server.start("codex").await;
    let callback = format!("{CALLBACK}?state={}&code=planted-code", started.state);
    assert_eq!(server.open(Method::GET, &callback, "").await.0, 200);
    let ended = server.ended(&started.path).await;
    assert_eq!(ended["status"], "failed", "{ended}");
    let written = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    let id = started.path.rsplit('/').next().unwrap();
    assert!(written.contains(&format!("sign-in {id} failed")), "{written}");
    assert!(!written.contains(&started.state));
}
