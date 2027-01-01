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

const LOGIN_SUCCESS_HTML: &str = r#"<!DOCTYPE html>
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
        <p>You have successfully logged in to Devin via cooker.</p>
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
/// A query without the login's state gets an error page and no result.
pub(crate) fn callback_response(query: &str, expected_state: &str) -> (u16, String, Option<CallbackResult>) {
    let get = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };
    let (code, state, error, description) = (get("code"), get("state"), get("error"), get("error_description"));
    let ours = state == expected_state;
    if !error.is_empty() || code.is_empty() || !ours {
        let mut message = error.clone();
        if !description.is_empty() {
            message = format!("{error}: {description}");
        }
        if message.is_empty() {
            let missing = if code.is_empty() {
                "missing authorization code"
            } else {
                "state mismatch"
            };
            message = missing.into();
        }
        let page = LOGIN_FAILURE_HTML.replacen("%s", &html_escape(&message), 1);
        let result = ours.then(|| CallbackResult {
            error: message,
            ..Default::default()
        });
        return (400, page, result);
    }
    (
        200,
        LOGIN_SUCCESS_HTML.to_owned(),
        Some(CallbackResult {
            code,
            state,
            error: String::new(),
        }),
    )
}

/// Go's `OAuthServer` on `127.0.0.1:<port>`: answers `/callback`, 404 elsewhere, and
/// sends `results` the first answer to a query that carries this login's `state`.
pub(super) async fn serve_callbacks(
    listener: tokio::net::TcpListener,
    state: String,
    results: tokio::sync::mpsc::Sender<CallbackResult>,
) {
    crate::sign_in::serve(listener, move |head| respond(head, &state, &results)).await;
}

fn respond(head: &[u8], state: &str, results: &tokio::sync::mpsc::Sender<CallbackResult>) -> String {
    let text = String::from_utf8_lossy(head);
    let (_, target) = crate::sign_in::request_line(&text);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (status, page) = if path == "/callback" {
        let (status, page, result) = callback_response(query, state);
        if let Some(result) = result {
            let _ = results.try_send(result);
        }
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
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    )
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
async fn login_with(auth: &DevinAuth, no_browser: bool, callback_port: u16) -> Result<AuthRecord, &'static str> {
    let pkce = generate_pkce().map_err(|_| "could not prepare Devin sign-in")?;
    let state = random_state().map_err(|_| "could not prepare Devin sign-in")?;
    let (code, token) = if no_browser {
        let url = auth.build_authorization_url("", &pkce.challenge, &state);
        print!("Visit the following URL to continue Devin authentication:\n{url}\n\n");
        let input = prompt("Paste the Devin authorization code or session token directly: ")
            .await
            .map_err(|_| "could not read Devin sign-in input")?;
        let (code, token) = parse_manual_paste(&input, &state).map_err(|_| "Devin authorization input rejected")?;
        if code.is_empty() && token.is_empty() {
            return Err("Devin sign-in canceled: no input");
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
            .map_err(|_| "Devin authorization code exchange failed")?;
        format_session_token(&token)
    } else {
        return Err("Devin authorization callback rejected");
    };
    auth.create_auth_record(&session_token)
        .await
        .map_err(|_| "could not verify the Devin account")
}

/// The browser half of `Login`: a loopback callback, with a manual paste offered after
/// five seconds and a five-minute limit.
async fn browser_callback(
    auth: &DevinAuth,
    pkce: &Pkce,
    state: &str,
    port: u16,
) -> Result<(String, String), &'static str> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                "Devin callback port is in use; choose another with --oauth-callback-port"
            } else {
                "could not bind the Devin callback listener"
            }
        })?;
    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let server = tokio::spawn(serve_callbacks(listener, state.to_owned(), tx));
    let _stop = AbortOnDrop(server);
    let redirect = format!("http://127.0.0.1:{actual}/callback");
    let url = auth.build_authorization_url(&redirect, &pkce.challenge, state);
    println!("Opening browser for Devin authentication...");
    if !crate::sign_in::open_browser(&url) {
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
    let accept = |result: CallbackResult| {
        if !result.error.is_empty() {
            return Err("Devin authorization callback rejected");
        }
        Ok((result.code, String::new()))
    };
    loop {
        tokio::select! {
            Some(result) = rx.recv() => return accept(result),
            () = &mut deadline => {
                return Err("Devin authorization callback timed out");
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
                    Err(_) => return Err("Devin authorization input rejected"),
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

/// Signs in with a browser or pasted credentials and saves the account under `auth-dir`.
/// Errors describe the failed step without including callback or upstream text.
pub async fn login(
    cfg: &ck_config::Config,
    no_browser: bool,
    callback_port: u16,
    save: Option<crate::login_store::LoginSave>,
) -> Result<PathBuf, &'static str> {
    let proxy = crate::proxy::Proxy::parse(cfg.proxy_url());
    let client = crate::proxy::GoClients::new(crate::proxy::Hooks::default()).get(&proxy);
    let mut auth = DevinAuth::new(client);
    if let Some(base) = crate::sign_in::test_provider() {
        auth = auth.with_app_base(&base).with_api_base(&base).with_server_base(&base);
    }
    let record = login_with(&auth, no_browser, callback_port).await?;
    let auth_dir = cfg.auth_dir.clone();
    const SAVE_FAILED: &str = "could not save the Devin credential";
    tokio::task::spawn_blocking(move || {
        let path = auth_dir.join(&record.file_name);
        crate::login_store::save_login(save.as_ref(), &[path], || save_record(&auth_dir, &record))
    })
    .await
    .map_err(|_| SAVE_FAILED)?
    .map_err(|_| SAVE_FAILED)
}

#[cfg(test)]
#[tokio::test]
async fn devin_login_reports_an_occupied_callback_port() {
    let occupied = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cfg = ck_config::Config::parse("").unwrap();
    let failure = login(&cfg, false, occupied.local_addr().unwrap().port(), None).await;
    assert_eq!(
        failure.unwrap_err(),
        "Devin callback port is in use; choose another with --oauth-callback-port"
    );
}
