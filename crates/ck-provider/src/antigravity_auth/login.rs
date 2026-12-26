//! The sign-in flow and its callback listener.

use super::*;

/// `-antigravity-login` options.
pub struct LoginOptions {
    pub no_browser: bool,
    pub callback_port: u16,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            no_browser: false,
            callback_port: DEFAULT_CALLBACK_PORT,
        }
    }
}

/// `CompleteAntigravityOAuth`: the code exchange, the account email and the project,
/// as the credential file's name and metadata (`BuildAntigravityAuth`).
pub async fn complete(
    oauth: &OAuth,
    code: &str,
    redirect_uri: &str,
    now: DateTime<Utc>,
) -> Result<(String, Map<String, Value>), AuthError> {
    let tokens = oauth
        .exchange_code(code, redirect_uri)
        .await
        .map_err(|e| e.wrap("antigravity: token exchange failed"))?;
    let access = tokens.access_token.trim();
    if access.is_empty() {
        return Err(AuthError::plain(
            "antigravity: token exchange returned empty access token",
        ));
    }
    let email = oauth
        .user_info(access)
        .await
        .map_err(|e| e.wrap("antigravity: fetch user info failed"))?;
    let project = required_project(oauth, access).await?;
    Ok(build_auth(&tokens, &email, &project, now))
}

/// The project of the signed-in account. Every request needs it, so a sign-in without one
/// is refused.
pub async fn required_project(oauth: &OAuth, access: &str) -> Result<String, AuthError> {
    let project = oauth
        .project_id(access)
        .await
        .map_err(|e| e.wrap("antigravity: failed to fetch project ID"))?;
    match project.trim() {
        "" => Err(AuthError::plain(
            "antigravity: project ID discovery returned empty project",
        )),
        project => Ok(project.to_owned()),
    }
}

/// `BuildAntigravityAuth`: file name and metadata of a new credential.
pub fn build_auth(tokens: &Tokens, email: &str, project: &str, now: DateTime<Utc>) -> (String, Map<String, Value>) {
    let mut metadata = refresh_patch(tokens, now).set;
    // A login keeps the refresh token as returned, even when empty.
    metadata.insert("refresh_token".into(), Value::String(tokens.refresh_token.clone()));
    let email = email.trim();
    if !email.is_empty() {
        metadata.insert("email".into(), Value::String(email.into()));
    }
    let project = project.trim();
    if !project.is_empty() {
        metadata.insert("project_id".into(), Value::String(project.into()));
    }
    (credential_file_name(email), metadata)
}

/// Saves a CLI or management login through the shared file-token store.
pub fn write_login(auth_dir: &Path, file_name: &str, metadata: &Map<String, Value>) -> Result<PathBuf, String> {
    crate::devin_auth::save_metadata_file(auth_dir, file_name, metadata, PROVIDER)
}

/// One OAuth callback (`callbackResult`).
#[derive(Default)]
pub(crate) struct Callback {
    pub(crate) code: String,
    pub(crate) error: String,
    pub(crate) state: String,
}

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callback")
            .field("code", &crate::redact::MASK)
            .field("error", &self.error)
            .field("state", &self.state)
            .finish()
    }
}

/// `startAntigravityCallbackServer`: `/oauth-callback` (any method) answers with Go's
/// pages and hands the trimmed parameters to the login; other paths get Go's 404.
async fn serve_callbacks(listener: tokio::net::TcpListener, results: tokio::sync::mpsc::Sender<Callback>) {
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            continue;
        };
        let results = results.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(10), respond(socket, results)).await;
        });
    }
}

async fn respond(
    mut socket: tokio::net::TcpStream,
    results: tokio::sync::mpsc::Sender<Callback>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut head = Vec::new();
    let mut byte = [0];
    while head.len() < 8192 && !head.ends_with(b"\r\n\r\n") {
        if socket.read(&mut byte).await? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head);
    let target = text
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (content_type, extra, body) = if path == "/oauth-callback" {
        // url.Values.Get: the first value of each parameter.
        let first = |key: &str| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.trim().to_owned())
                .unwrap_or_default()
        };
        let callback = Callback {
            code: first("code"),
            error: first("error"),
            state: first("state"),
        };
        let ok = !callback.code.is_empty() && callback.error.is_empty();
        let _ = results.try_send(callback);
        let body = if ok {
            "<h1>Login successful</h1><p>You can close this window.</p>"
        } else {
            "<h1>Login failed</h1><p>Please check the CLI output.</p>"
        };
        ("text/html; charset=utf-8", "", body)
    } else {
        (
            "text/plain; charset=utf-8",
            "X-Content-Type-Options: nosniff\r\n",
            "404 page not found\n",
        )
    };
    let status = if path == "/oauth-callback" {
        "200 OK"
    } else {
        "404 Not Found"
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

/// `-antigravity-login`: the browser flow, then `Manager.Login`'s save. Returns the
/// credential path and the account label.
pub async fn login(
    auth_dir: &Path,
    cfg: &Config,
    options: &LoginOptions,
    save: Option<crate::login_store::LoginSave>,
) -> Result<(PathBuf, String), String> {
    let port = if options.callback_port == 0 {
        DEFAULT_CALLBACK_PORT
    } else {
        options.callback_port
    };
    let state = crate::oauth::random_hex(16).map_err(|e| transport_text(&e))?;
    let listener = match crate::claude_login::listen_any(port) {
        Ok(listener) => listener,
        Err(_) => tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .map_err(|e| format!("antigravity: failed to start callback server: listen tcp :{port}: {e}"))?,
    };
    let (tx, mut callbacks) = tokio::sync::mpsc::channel(1);
    let server = tokio::spawn(serve_callbacks(listener, tx));
    let redirect = redirect_uri(port);
    let url = auth_url(&state, &redirect);
    let show_manual = || {
        crate::claude_login::print_ssh_tunnel_instructions(port);
        println!("Visit the following URL to continue authentication:\n{url}");
    };
    if options.no_browser {
        show_manual();
    } else {
        println!("Opening browser for antigravity authentication");
        if !open_browser(&url) {
            tracing::warn!("No browser available; please open the URL manually");
            show_manual();
        }
    }
    println!("Waiting for antigravity authentication callback...");
    let result = async {
        let callback = wait_for_callback(&mut callbacks).await?;
        if !callback.error.is_empty() {
            return Err(format!("antigravity: authentication failed: {}", callback.error));
        }
        if callback.state != state {
            return Err("antigravity: invalid state".to_owned());
        }
        if callback.code.is_empty() {
            return Err("antigravity: missing authorization code".to_owned());
        }
        // NewAntigravityAuth(cfg, nil): the global proxy (util.SetProxy).
        let proxy = Proxy::parse(
            cfg.document
                .get("requests")
                .and_then(|r| r.get("proxy-url"))
                .and_then(serde_yaml_ng::Value::as_str)
                .unwrap_or_default(),
        );
        let oauth = OAuth::new(GoClients::new(Default::default()).get(&proxy));
        let (file_name, metadata) = complete(&oauth, &callback.code, &redirect, Utc::now())
            .await
            .map_err(|e| e.message)?;
        if let Some(project) = metadata.get("project_id").and_then(Value::as_str) {
            tracing::info!("antigravity: obtained project ID {}", hide(project));
            println!("Using GCP project: {}", hide(project));
        }
        let label = metadata
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("antigravity")
            .to_owned();
        let directory = auth_dir.to_owned();
        let path = tokio::task::spawn_blocking(move || {
            let path = directory.join(&file_name);
            crate::login_store::save_login(save.as_ref(), &[path], || {
                write_login(&directory, &file_name, &metadata)
            })
        })
        .await
        .map_err(|_| "antigravity: credential publication failed".to_owned())??;
        Ok((path, label))
    }
    .await;
    server.abort();
    let _ = server.await;
    result
}

/// The wait: the first callback, a pasted callback URL after 15 seconds, or the
/// five-minute timeout.
async fn wait_for_callback(callbacks: &mut tokio::sync::mpsc::Receiver<Callback>) -> Result<Callback, String> {
    let deadline = tokio::time::sleep(Duration::from_secs(300));
    tokio::pin!(deadline);
    let manual = async {
        tokio::time::sleep(Duration::from_secs(15)).await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            use std::io::Write;
            print!("Paste the antigravity callback URL (or press Enter to keep waiting): ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = tx.send(std::io::stdin().read_line(&mut line).map(|_| line));
        });
        rx.await
            .unwrap_or_else(|_| Err(std::io::Error::other("prompt thread ended")))
    };
    tokio::pin!(manual);
    let mut prompted = false;
    loop {
        tokio::select! {
            biased;
            Some(callback) = callbacks.recv() => return Ok(callback),
            () = &mut deadline => return Err("antigravity: authentication timed out".into()),
            input = &mut manual, if !prompted => {
                prompted = true;
                let input = input.map_err(|e| e.to_string())?;
                match crate::claude_login::parse_callback_input(&input)? {
                    Some(parsed) => {
                        return Ok(Callback {
                            code: parsed.code,
                            error: parsed.error,
                            state: parsed.state,
                        })
                    }
                    None => continue,
                }
            }
        }
    }
}

/// Opens `url` in the desktop browser; `false` when none is available.
fn open_browser(url: &str) -> bool {
    #[cfg(target_os = "linux")]
    let command = std::process::Command::new("xdg-open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "macos")]
    let command = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let command = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let command: std::io::Result<std::process::Child> = Err(std::io::Error::other("no browser"));
    command.is_ok()
}
