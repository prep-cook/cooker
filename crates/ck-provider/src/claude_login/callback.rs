//! The loopback server that receives the sign-in callback.

use super::*;

/// Go's `OAuthServer` mux. One request per connection (`Connection: close`).
pub(super) async fn serve(listener: tokio::net::TcpListener, results: mpsc::Sender<Callback>) {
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

async fn respond(mut socket: tokio::net::TcpStream, results: mpsc::Sender<Callback>) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0];
    while head.len() < 8192 && !head.ends_with(b"\r\n\r\n") {
        if socket.read(&mut byte).await? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let line = String::from_utf8_lossy(&head);
    let mut parts = line.lines().next().unwrap_or_default().split_whitespace();
    let (method, target) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let (status, content_type, extra, body) = route(method, target, &results);
    let reason = match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Method Not Allowed",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    response.push_str(&body);
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

/// Status, Content-Type, extra header lines and body, as Go's handlers write them.
fn route(method: &str, target: &str, results: &mpsc::Sender<Callback>) -> (u16, &'static str, String, String) {
    const TEXT: &str = "text/plain; charset=utf-8";
    const HTML: &str = "text/html; charset=utf-8";
    let nosniff = || "X-Content-Type-Options: nosniff\r\n".to_owned();
    let url = url::Url::parse(&format!("http://localhost{target}")).ok();
    let path = url.as_ref().map(url::Url::path).unwrap_or_default();
    let get = |key: &str| {
        url.as_ref()
            .and_then(|u| u.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned()))
            .unwrap_or_default()
    };
    // sendResult: the first result wins; later ones are dropped.
    let send = |callback: Callback| {
        let _ = results.try_send(callback);
    };
    match path {
        "/callback" if method != "GET" => (405, TEXT, nosniff(), "Method not allowed\n".into()),
        "/callback" => {
            let (code, state, error) = (get("code"), get("state"), get("error"));
            if !error.is_empty() {
                let body = format!("OAuth error: {error}\n");
                send(Callback {
                    error,
                    ..Default::default()
                });
                (400, TEXT, nosniff(), body)
            } else if code.is_empty() {
                send(Callback {
                    error: "no_code".into(),
                    ..Default::default()
                });
                (400, TEXT, nosniff(), "No authorization code received\n".into())
            } else if state.is_empty() {
                send(Callback {
                    error: "no_state".into(),
                    ..Default::default()
                });
                (400, TEXT, nosniff(), "No state parameter received\n".into())
            } else {
                send(Callback {
                    code,
                    state,
                    ..Default::default()
                });
                let body = if method == "GET" || method == "HEAD" {
                    "<a href=\"/success\">Found</a>.\n\n".into()
                } else {
                    String::new()
                };
                (302, HTML, "Location: /success\r\n".into(), body)
            }
        }
        "/success" => {
            let setup = get("setup_required") == "true";
            let mut platform = get("platform_url");
            if platform.is_empty() {
                platform = "https://console.anthropic.com/".into();
            }
            (200, HTML, String::new(), success_html(setup, &platform))
        }
        _ => (404, TEXT, nosniff(), "404 page not found\n".into()),
    }
}

/// `generateSuccessHTML`. The platform URL is HTML-escaped: Go inserts the query value
/// verbatim, which lets any local page inject markup into this origin. Ordinary URLs
/// render identically.
pub(super) fn success_html(setup_required: bool, platform_url: &str) -> String {
    let escaped = platform_url
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;");
    let notice = if setup_required {
        SETUP_NOTICE_HTML.replace("{{PLATFORM_URL}}", &escaped)
    } else {
        String::new()
    };
    SUCCESS_HTML
        .replace("{{PLATFORM_URL}}", &escaped)
        .replacen("{{SETUP_NOTICE}}", &notice, 1)
}
