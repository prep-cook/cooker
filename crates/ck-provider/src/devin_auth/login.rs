//! The sign-in flow, its callback listener and pasted codes.

use super::*;

/// A pasted value that is neither a code, a callback URL nor a token
/// (`errDevinUnrecognizedPaste`).
pub const UNRECOGNIZED_PASTE: &str = "unrecognized devin authorization code or token format";

/// `parseDevinManualPaste`: `(code, token)` from a pasted authorization code, callback
/// URL or session token. Empty input gives two empty values.
pub fn parse_manual_paste(input: &str, expected_state: &str) -> Result<(String, String), String> {
    let trimmed = input.trim().trim_matches(['"', '\'']).trim();
    if trimmed.is_empty() {
        return Ok(Default::default());
    }
    if trimmed.starts_with(TOKEN_PREFIX) || trimmed.starts_with("eyJ") {
        return Ok((String::new(), trimmed.to_owned()));
    }
    if let Ok(Some(parsed)) = crate::claude_login::parse_callback_input(trimmed) {
        let mut error = parsed.error.trim().to_owned();
        if !error.is_empty() {
            let description = parsed.description.trim();
            if !description.is_empty() {
                error = format!("{error}: {description}");
            }
            return Err(format!("devin oauth error: {error}"));
        }
        if !parsed.code.is_empty() {
            if !expected_state.is_empty() && !parsed.state.is_empty() && parsed.state != expected_state {
                return Err("devin oauth state mismatch (possible CSRF)".into());
            }
            return Ok((parsed.code, String::new()));
        }
    }
    if !trimmed.contains([' ', '\t', '\r', '\n', '/', '?', '#', '=']) {
        return Ok((trimmed.to_owned(), String::new()));
    }
    Err(UNRECOGNIZED_PASTE.into())
}

pub(super) const LOGIN_SUCCESS_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <title>Authentication Successful - Devin</title>
    <style>
        body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; display: flex; justify-content: center; align-items: center; height: 100vh; margin: 0; background: #0f172a; color: #f8fafc; }
        .card { background: #1e293b; padding: 2.5rem; border-radius: 12px; box-shadow: 0 8px 30px rgba(0,0,0,0.4); text-align: center; max-width: 420px; }
        h2 { margin-top: 0; color: #38bdf8; }
        p { color: #94a3b8; font-size: 15px; }
    </style>
</head>
<body>
    <div class="card">
        <h2>Authentication Complete</h2>
        <p>You have successfully logged in to Devin via CLIProxyAPI.</p>
        <p>You may safely close this window and return to your terminal.</p>
    </div>
</body>
</html>"#;

const LOGIN_FAILURE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <title>Authentication Failed - Devin</title>
    <style>
        body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; display: flex; justify-content: center; align-items: center; height: 100vh; margin: 0; background: #0f172a; color: #f8fafc; }
        .card { background: #1e293b; padding: 2.5rem; border-radius: 12px; box-shadow: 0 8px 30px rgba(0,0,0,0.4); text-align: center; max-width: 420px; }
        h2 { margin-top: 0; color: #f87171; }
        p { color: #94a3b8; font-size: 15px; }
    </style>
</head>
<body>
    <div class="card">
        <h2>Authentication Failed</h2>
        <p>Devin authentication encountered an error: %s</p>
        <p>Please check your terminal and try again.</p>
    </div>
</body>
</html>"#;

/// Go `html.EscapeString`.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&#34;"),
            c => out.push(c),
        }
    }
    out
}

/// What the loopback `/callback` received (`OAuthResult`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallbackResult {
    pub code: String,
    pub state: String,
    pub error: String,
}

impl std::fmt::Debug for CallbackResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackResult")
            .field("code", &crate::redact::MASK)
            .field("state", &self.state)
            .field("error", &self.error)
            .finish()
    }
}

/// `OAuthServer.handleCallback`: the HTTP status, page and result for a callback query.
pub(crate) fn callback_response(query: &str) -> (u16, String, CallbackResult) {
    let get = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };
    let (code, state, error, description) = (get("code"), get("state"), get("error"), get("error_description"));
    if !error.is_empty() || code.is_empty() {
        let mut message = error.clone();
        if !description.is_empty() {
            message = format!("{error}: {description}");
        }
        if message.is_empty() {
            message = "missing authorization code".into();
        }
        let page = LOGIN_FAILURE_HTML.replacen("%s", &html_escape(&message), 1);
        return (
            400,
            page,
            CallbackResult {
                error: message,
                ..Default::default()
            },
        );
    }
    (
        200,
        LOGIN_SUCCESS_HTML.to_owned(),
        CallbackResult {
            code,
            state,
            error: String::new(),
        },
    )
}

/// Go's `OAuthServer` on `127.0.0.1:<port>`: answers `/callback`, 404 elsewhere, and
/// sends the first result to `results`.
async fn serve_callbacks(listener: tokio::net::TcpListener, results: tokio::sync::mpsc::Sender<CallbackResult>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            continue;
        };
        let results = results.clone();
        tokio::spawn(async move {
            let work = async move {
                let (read, mut write) = socket.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.ok()?;
                let target = line.split_whitespace().nth(1)?.to_owned();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).await.ok()? == 0 || header.trim().is_empty() {
                        break;
                    }
                }
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                let (status, page) = if path == "/callback" {
                    let (status, page, result) = callback_response(query);
                    let _ = results.try_send(result);
                    (status, page)
                } else {
                    (404, "404 page not found\n".to_owned())
                };
                let reason = if status == 200 {
                    "OK"
                } else if status == 400 {
                    "Bad Request"
                } else {
                    "Not Found"
                };
                let content_type = if status == 404 {
                    "text/plain; charset=utf-8"
                } else {
                    "text/html; charset=utf-8"
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
                write.write_all(response.as_bytes()).await.ok()
            };
            let _ = tokio::time::timeout(Duration::from_secs(10), work).await;
        });
    }
}

/// One prompt read on a detached thread (`misc.AsyncPrompt`).
pub(super) async fn prompt(message: &'static str) -> std::io::Result<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        use std::io::Write;
        print!("{message}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line).map(|_| line);
        let _ = tx.send(read);
    });
    rx.await
        .unwrap_or_else(|_| Err(std::io::Error::other("prompt thread ended")))
}

/// `DevinAuthenticator.Login`: the session token from a browser callback, a pasted
/// callback URL or code, or a pasted token; then the auth record.
pub(crate) async fn login_with(auth: &DevinAuth, no_browser: bool, callback_port: u16) -> Result<AuthRecord, String> {
    let pkce = generate_pkce().map_err(|e| format!("devin pkce generation failed: {e}"))?;
    let state = random_state().map_err(|e| format!("devin state generation failed: {e}"))?;
    let (code, token) = if no_browser {
        let url = auth.build_authorization_url("", &pkce.challenge, &state);
        print!("Visit the following URL to continue Devin authentication:\n{url}\n\n");
        let input = prompt("Paste the Devin authorization code or session token directly: ")
            .await
            .map_err(|e| format!("failed to read devin input: {e}"))?;
        let (code, token) = parse_manual_paste(&input, &state)?;
        if code.is_empty() && token.is_empty() {
            return Err("devin authentication canceled: empty input received".into());
        }
        (code, token)
    } else {
        browser_callback(auth, &pkce, &state, callback_port).await?
    };
    let session_token = if !token.is_empty() {
        format_session_token(&token)
    } else if !code.is_empty() {
        let token = auth
            .exchange_code(&code, &pkce.verifier)
            .await
            .map_err(|e| format!("failed to exchange devin authorization code: {e}"))?;
        format_session_token(&token)
    } else {
        return Err("no authorization code or token received".into());
    };
    auth.create_auth_record(&session_token).await
}

/// The browser half of `Login`: a loopback callback, with a manual paste offered after
/// five seconds and a five-minute limit.
async fn browser_callback(auth: &DevinAuth, pkce: &Pkce, state: &str, port: u16) -> Result<(String, String), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| {
        format!(
            "failed to start devin oauth callback server: failed to bind local OAuth server to 127.0.0.1:{port}: {e}"
        )
    })?;
    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let server = tokio::spawn(serve_callbacks(listener, tx));
    let _stop = AbortOnDrop(server);
    let redirect = format!("http://127.0.0.1:{actual}/callback");
    let url = auth.build_authorization_url(&redirect, &pkce.challenge, state);
    println!("Opening browser for Devin authentication...");
    if !crate::kimi_auth::open_browser(&url) {
        tracing::warn!("No browser available; please open the URL manually");
        crate::claude_login::print_ssh_tunnel_instructions(actual);
        println!("Visit the following URL to continue authentication:\n{url}");
    }
    println!("Waiting for Devin authentication callback...");
    let deadline = tokio::time::sleep(Duration::from_secs(5 * 60));
    tokio::pin!(deadline);
    let manual_delay = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(manual_delay);
    let mut delay_done = false;
    let mut manual: Option<std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>>> = None;
    let accept = |result: CallbackResult| -> Result<(String, String), String> {
        if !result.error.is_empty() {
            return Err(format!("devin oauth error: {}", result.error));
        }
        if !state.is_empty() && result.state != state {
            return Err("devin oauth state mismatch (possible CSRF)".into());
        }
        Ok((result.code, String::new()))
    };
    loop {
        tokio::select! {
            Some(result) = rx.recv() => return accept(result),
            () = &mut deadline => {
                return Err("devin oauth callback failed: devin authentication timed out".into());
            }
            () = &mut manual_delay, if !delay_done => {
                delay_done = true;
                if let Ok(result) = rx.try_recv() {
                    return accept(result);
                }
                manual = Some(Box::pin(prompt(
                    "Paste the Devin callback URL, authorization code, or session token directly (or press Enter to keep waiting): ",
                )));
            }
            input = async { manual.as_mut().expect("guarded").await }, if manual.is_some() => {
                manual = None;
                let Ok(input) = input else {
                    continue;
                };
                match parse_manual_paste(&input, state) {
                    Err(e) if e == UNRECOGNIZED_PASTE => continue,
                    Err(e) => return Err(e),
                    Ok((code, token)) if !token.is_empty() || !code.is_empty() => return Ok((code, token)),
                    Ok(_) => {}
                }
            }
        }
    }
}

struct AbortOnDrop(pub(super) tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `--devin-login` (`DoDevinLogin`): browser or headless login through
/// `requests.proxy-url`, then the credential in `auth-dir`. Failures are logged and the
/// command still exits normally, as in Go.
pub async fn login(
    cfg: &ck_config::Config,
    no_browser: bool,
    callback_port: u16,
    save: Option<crate::login_store::LoginSave>,
) -> Option<PathBuf> {
    let proxy = cfg
        .document
        .get("requests")
        .and_then(|r| r.get("proxy-url"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let client = crate::proxy::GoClients::new(crate::proxy::Hooks::default()).get(&crate::proxy::Proxy::parse(proxy));
    let auth = DevinAuth::new(client);
    let record = match login_with(&auth, no_browser, callback_port).await {
        Ok(record) => record,
        Err(_) => {
            // The callback and exchange can return untrusted text to this CLI entry point.
            tracing::error!("Devin authentication failed before credential save");
            return None;
        }
    };
    let auth_dir = cfg.auth_dir.clone();
    let saved = {
        let record = record.clone();
        tokio::task::spawn_blocking(move || {
            let path = auth_dir.join(&record.file_name);
            crate::login_store::save_login(save.as_ref(), &[path], || save_record(&auth_dir, &record))
        })
        .await
        .map_err(|_| "credential publication failed".to_owned())
        .and_then(|r| r)
    };
    let path = match saved {
        Ok(path) => path,
        Err(e) => {
            tracing::error!("Devin authentication failed: {e}");
            return None;
        }
    };
    Some(path)
}
