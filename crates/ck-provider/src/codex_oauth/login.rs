//! Interactive browser and device login.

use super::*;

/// `GenerateRandomState`: 16 random bytes, hex.
pub(super) fn random_state() -> Result<String, ExecError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| oauth_error(500, "secure random source unavailable"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// `GenerateAuthURL`. Go's `url.Values.Encode` sorts parameters.
pub fn authorize_url(state: &str, challenge: &str, port: u16) -> String {
    let redirect = redirect_uri(port);
    let mut url = Url::parse(AUTH_URL).expect("constant URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", CLIENT_ID),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("codex_cli_simplified_flow", "true"),
        ("id_token_add_organizations", "true"),
        ("prompt", "login"),
        ("redirect_uri", &redirect),
        ("response_type", "code"),
        ("scope", "openid email profile offline_access"),
        ("state", state),
    ]);
    url.into()
}

pub struct LoginOptions {
    pub callback_port: u16,
    pub no_browser: bool,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            callback_port: DEFAULT_CALLBACK_PORT,
            no_browser: false,
        }
    }
}

fn open_browser(url: &str) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = url;
}

/// Browser PKCE login (`-codex-login`). Only the explicit CLI flag calls this.
pub async fn login(
    auth_dir: &Path,
    options: &LoginOptions,
    save: Option<crate::login_store::LoginSave>,
) -> Result<PathBuf, ExecError> {
    let port = options.callback_port;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|_| oauth_error(500, &format!("port {port} is already in use")))?;
    let (verifier, challenge) = crate::oauth::pkce()?;
    let state = random_state()?;
    let url = authorize_url(&state, &challenge, port);
    if !options.no_browser {
        println!("Opening browser for Codex authentication");
        open_browser(&url);
    }
    println!("Visit the following URL to continue authentication:\n{url}");
    println!("Waiting for Codex authentication callback...");
    let manual = async {
        // Go offers one paste prompt after 15 seconds for remote/headless logins.
        tokio::time::sleep(Duration::from_secs(15)).await;
        match prompt_line(
            "Paste the Codex callback URL (or press Enter to keep waiting): ",
            || {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).map(|_| line)
            },
        )
        .await
        {
            Ok(line) if line.trim().is_empty() => std::future::pending().await,
            Ok(line) => parse_manual_callback(&line),
            Err(_) => Err(oauth_error(400, "failed to read callback URL")),
        }
    };
    let callback = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(300), callback(&listener)) => {
            result.map_err(|_| oauth_error(408, "timeout waiting for OAuth callback"))?
        }
        result = manual => result,
    }?;
    if let Some(error) = callback.error {
        return Err(oauth_error(400, &format!("codex oauth error: {error}")));
    }
    if callback.state != state {
        return Err(oauth_error(400, "state mismatch"));
    }
    let client = plain_client()?;
    let tokens = CodexOAuth::new(client)
        .exchange(&callback.code, &redirect_uri(port), &verifier)
        .await?;
    let dir = auth_dir.to_owned();
    tokio::task::spawn_blocking(move || write_login(&dir, &tokens, save.as_ref()))
        .await
        .map_err(|_| oauth_error(500, "credential publication failed"))?
}

/// One prompt on a detached OS thread (`misc.AsyncPrompt`). Unlike `spawn_blocking`, an
/// abandoned read never keeps the runtime from shutting down once the callback wins.
/// EOF yields the partial line, as Go's prompt does.
pub(super) async fn prompt_line(
    prompt: &'static str,
    read: impl FnOnce() -> std::io::Result<String> + Send + 'static,
) -> std::io::Result<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        use std::io::Write;
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let _ = tx.send(read());
    });
    rx.await
        .unwrap_or_else(|_| Err(std::io::Error::other("prompt thread ended")))
}

/// Device-code login (`-codex-device-login`).
pub async fn device_login(
    auth_dir: &Path,
    options: &LoginOptions,
    save: Option<crate::login_store::LoginSave>,
) -> Result<PathBuf, ExecError> {
    let oauth = CodexOAuth::new(plain_client()?);
    device_login_with(auth_dir, options, save, oauth).await
}

/// Device login through an explicit OAuth client; local mocks use its endpoint port.
pub async fn device_login_with(
    auth_dir: &Path,
    options: &LoginOptions,
    save: Option<crate::login_store::LoginSave>,
    oauth: CodexOAuth,
) -> Result<PathBuf, ExecError> {
    let code = oauth.device_code().await?;
    println!("Starting Codex device authentication...");
    println!("Codex device URL: {DEVICE_VERIFICATION_URL}");
    println!("Codex device code: {}", code.user_code);
    if !options.no_browser {
        open_browser(DEVICE_VERIFICATION_URL);
    }
    let tokens = oauth.device_poll(&code, Duration::from_secs(15 * 60)).await?;
    let dir = auth_dir.to_owned();
    tokio::task::spawn_blocking(move || write_login(&dir, &tokens, save.as_ref()))
        .await
        .map_err(|_| oauth_error(500, "credential publication failed"))?
}

pub(crate) fn plain_client() -> Result<wreq::Client, ExecError> {
    wreq::Client::builder()
        .redirect(wreq::redirect::Policy::none())
        .build()
        .map_err(|_| oauth_error(500, "cannot create OAuth transport"))
}

#[derive(PartialEq, Eq)]
pub(crate) struct Callback {
    pub code: String,
    pub state: String,
    pub error: Option<String>,
    /// The client ID Sign in with ChatGPT issued (Go `OAuthResult.ClientID`).
    pub client_id: String,
}

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callback")
            .field("code", &crate::redact::MASK)
            .field("state", &self.state)
            .field("error", &self.error)
            .field("client_id", &self.client_id)
            .finish()
    }
}

/// `misc.ParseOAuthCallback` for a pasted URL or query string.
pub(super) fn parse_manual_callback(input: &str) -> Result<Callback, ExecError> {
    let trimmed = input.trim();
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else if trimmed.starts_with('?') {
        format!("http://localhost{trimmed}")
    } else if trimmed.contains(['/', '?', '#', ':']) {
        format!("http://{trimmed}")
    } else if trimmed.contains('=') {
        format!("http://localhost/?{trimmed}")
    } else {
        return Err(oauth_error(400, "invalid callback URL"));
    };
    let url = Url::parse(&candidate).map_err(|_| oauth_error(400, "invalid callback URL"))?;
    fn first<'a>(
        mut pairs: impl Iterator<Item = (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>)>,
        k: &str,
    ) -> String {
        pairs
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    }
    let query = |k: &str| first(url.query_pairs(), k);
    let fragment = |k: &str| {
        url.fragment()
            .map(|f| first(url::form_urlencoded::parse(f.as_bytes()), k))
            .unwrap_or_default()
    };
    let pick = |k: &str| Some(query(k)).filter(|s| !s.is_empty()).unwrap_or_else(|| fragment(k));
    let (mut code, mut state, mut error) = (pick("code"), pick("state"), pick("error"));
    let description = pick("error_description");
    if !code.is_empty()
        && state.is_empty()
        && let Some((c, s)) = code.clone().split_once('#')
    {
        code = c.to_owned();
        state = s.to_owned();
    }
    if error.is_empty() && !description.is_empty() {
        error = description;
    }
    if code.is_empty() && error.is_empty() {
        return Err(oauth_error(400, "callback URL missing code"));
    }
    Ok(Callback {
        code,
        state,
        error: (!error.is_empty()).then_some(error),
        client_id: String::new(),
    })
}

const SUCCESS_HTML: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"><title>Authentication Successful - Codex</title></head><body><h1>Authentication successful</h1><p>You can close this window and return to the terminal.</p></body></html>";

/// The local callback listener (`/auth/callback`, `/success`). One request per
/// connection; anything else gets 404.
// ponytail: bounded HTTP/1 parser, not a general server; Go's styled success page with the
// platform setup notice is reduced to a short page.
pub(crate) async fn callback(listener: &tokio::net::TcpListener) -> Result<Callback, ExecError> {
    loop {
        let (mut socket, _) = listener
            .accept()
            .await
            .map_err(|_| oauth_error(500, "callback listener failed"))?;
        let handled = tokio::time::timeout(Duration::from_secs(10), async {
            let mut head = Vec::new();
            let mut byte = [0u8];
            while head.len() < 8192 && !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).await? == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let (response, result) = route_callback(&head);
            socket.write_all(response.as_bytes()).await?;
            Ok::<_, std::io::Error>(result)
        })
        .await;
        if let Ok(Ok(Some(result))) = handled {
            return Ok(result);
        }
    }
}

fn http_response(status: &str, content_type: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub(super) fn route_callback(head: &[u8]) -> (String, Option<Callback>) {
    let text = String::from_utf8_lossy(head);
    let mut line = text.lines().next().unwrap_or_default().split_whitespace();
    let (method, target) = (line.next().unwrap_or_default(), line.next().unwrap_or_default());
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return (http_response("400 Bad Request", "text/plain", "", "bad request"), None);
    };
    match url.path() {
        "/success" => (
            http_response("200 OK", "text/html; charset=utf-8", "", SUCCESS_HTML),
            None,
        ),
        "/auth/callback" if method != "GET" => (
            http_response(
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                "",
                "Method not allowed\n",
            ),
            None,
        ),
        "/auth/callback" => {
            let get = |k: &str| {
                url.query_pairs()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default()
            };
            let bad = |message: &str, error: &str| {
                (
                    http_response(
                        "400 Bad Request",
                        "text/plain; charset=utf-8",
                        "",
                        &format!("{message}\n"),
                    ),
                    Some(Callback {
                        code: String::new(),
                        state: String::new(),
                        error: Some(error.to_owned()),
                        client_id: String::new(),
                    }),
                )
            };
            let error = get("error");
            if !error.is_empty() {
                return bad(&format!("OAuth error: {error}"), &error);
            }
            if get("code").is_empty() {
                return bad("No authorization code received", "no_code");
            }
            if get("state").is_empty() {
                return bad("No state parameter received", "no_state");
            }
            (
                http_response("302 Found", "text/html; charset=utf-8", "Location: /success\r\n", ""),
                Some(Callback {
                    code: get("code"),
                    state: get("state"),
                    error: None,
                    client_id: get("client_id").trim().to_owned(),
                }),
            )
        }
        _ => (
            http_response("404 Not Found", "text/plain; charset=utf-8", "", "404 page not found\n"),
            None,
        ),
    }
}
