//! The loopback server that receives the sign-in callback.

use super::*;

/// Go's `OAuthServer` mux. One request per connection (`Connection: close`). Only a
/// callback that carries this login's `state` reaches `results`.
pub(super) async fn serve(listener: tokio::net::TcpListener, state: String, results: mpsc::Sender<Callback>) {
    crate::sign_in::serve(listener, move |head| respond(head, &state, &results)).await;
}

fn respond(head: &[u8], state: &str, results: &mpsc::Sender<Callback>) -> String {
    let line = String::from_utf8_lossy(head);
    let (method, target) = crate::sign_in::request_line(&line);
    let (status, content_type, extra, body) = route(method, target, state, results);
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
    response
}

/// Status, Content-Type, extra header lines and body, as Go's handlers write them.
fn route(
    method: &str,
    target: &str,
    expected: &str,
    results: &mpsc::Sender<Callback>,
) -> (u16, &'static str, String, String) {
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
    match path {
        "/callback" if method != "GET" => (405, TEXT, nosniff(), "Method not allowed\n".into()),
        "/callback" => {
            let (code, state, error) = (get("code"), get("state"), get("error"));
            // A request without this login's state gets its page and changes nothing.
            let ours = state == expected;
            // sendResult: the first result wins; later ones are dropped.
            let send = |callback: Callback| {
                if ours {
                    let _ = results.try_send(callback);
                }
            };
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
                (400, TEXT, nosniff(), "No state parameter received\n".into())
            } else if !ours {
                (400, TEXT, nosniff(), "State mismatch\n".into())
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
        // The page is fixed: any page can send a browser here, so no query value reaches it.
        "/success" => (200, HTML, String::new(), SUCCESS_HTML.into()),
        _ => (404, TEXT, nosniff(), "404 page not found\n".into()),
    }
}
