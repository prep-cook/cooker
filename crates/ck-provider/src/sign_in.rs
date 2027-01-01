//! What the sign-ins share: the loopback callback listener and the check of what a
//! sign-in server asks the program to print and open.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The shortest wait between two polls of [`test_provider`].
pub(crate) const TEST_POLL: Duration = Duration::from_millis(10);

/// The address every command-line sign-in asks in place of its provider's, so that a test
/// of the binary runs one to its end: `COOKER_TEST_LOGIN_BASE`, on loopback only. A
/// release build does not read it.
pub(crate) fn test_provider() -> Option<String> {
    let name = cfg!(debug_assertions).then_some("COOKER_TEST_LOGIN_BASE")?;
    let base = std::env::var(name).ok()?;
    // The value is not echoed: it could hold a password.
    assert!(
        is_loopback_origin(&base),
        "{name} must be http://127.0.0.1:<port> and nothing else"
    );
    Some(base)
}

/// Whether `base` is plain HTTP to a port of 127.0.0.1 and names nothing else. A prefix check
/// would pass `http://127.0.0.1:1@host`, where what looks like the address is a user name.
fn is_loopback_origin(base: &str) -> bool {
    let address = base
        .strip_prefix("http://")
        .and_then(|rest| rest.parse::<SocketAddrV4>().ok());
    address.is_some_and(|address| *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0)
}

/// Opens `url` in the desktop browser; returns whether a launcher started.
pub(crate) fn open_browser(url: &str) -> bool {
    let launcher = match std::env::consts::OS {
        "macos" => "open",
        "windows" => "rundll32",
        _ => "xdg-open",
    };
    let mut command = std::process::Command::new(launcher);
    if std::env::consts::OS == "windows" {
        command.arg("url.dll,FileProtocolHandler");
    }
    command
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// The most a callback listener reads of a request: the request line and the headers
/// together, so no line is longer either. A browser sends every cookie of the host,
/// whatever its port, so this leaves room for them.
const MAX_HEAD: usize = 16 * 1024;
const HEAD_TOO_LARGE: &str =
    "HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Why a sign-in stops on an answer that [`safe_to_show`] refuses.
pub(crate) const UNSAFE_ANSWER: &str = "the server sent no https verification URL, or control characters";

/// The request head on `socket`; `None` when there is none to answer: the peer closed
/// before its end, or it reached [`MAX_HEAD`] without one and was refused here.
pub(crate) async fn read_head(socket: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() == MAX_HEAD {
            socket.write_all(HEAD_TOO_LARGE.as_bytes()).await?;
            socket.shutdown().await?;
            return Ok(None);
        }
        if socket.read(&mut byte).await? == 0 {
            return Ok(None);
        }
        head.push(byte[0]);
    }
    Ok(Some(head))
}

/// The method and target of a request head.
pub(crate) fn request_line(head: &str) -> (&str, &str) {
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    (parts.next().unwrap_or_default(), parts.next().unwrap_or_default())
}

/// Serves `listener` until the task is aborted, one request per connection and 10
/// seconds for each: `answer` turns a request head into the whole response.
pub(crate) async fn serve(listener: TcpListener, answer: impl Fn(&[u8]) -> String + Clone + Send + 'static) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            continue;
        };
        let answer = answer.clone();
        tokio::spawn(async move {
            let exchange = async move {
                if let Some(head) = read_head(&mut socket).await? {
                    let response = answer(&head);
                    socket.write_all(response.as_bytes()).await?;
                    socket.shutdown().await?;
                }
                std::io::Result::Ok(())
            };
            let _ = tokio::time::timeout(Duration::from_secs(10), exchange).await;
        });
    }
}

/// Whether a sign-in server's answer may be printed and its URL opened: every URL it
/// names is `https` and nothing holds a control character. A desktop opener also takes
/// files and other programs' schemes, and a terminal obeys escape sequences. A URL the
/// server leaves out is empty, and it must name at least one.
pub(crate) fn safe_to_show(urls: [&str; 2], user_code: &str) -> bool {
    let plain = |text: &str| !text.chars().any(char::is_control);
    let https = |url: &str| url::Url::parse(url).is_ok_and(|parsed| parsed.scheme() == "https");
    let shown = |url: &str| url.is_empty() || (plain(url) && https(url));
    plain(user_code) && urls != ["", ""] && urls.into_iter().all(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loopback_port_stands_in_for_a_provider() {
        assert!(is_loopback_origin("http://127.0.0.1:9000"));
        for refused in [
            "",
            "127.0.0.1:9000",
            "https://127.0.0.1:9000",
            "http://127.0.0.1",
            "http://127.0.0.1:",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            "http://127.0.0.2:9000",
            "http://localhost:9000",
            "http://[::1]:9000",
            "http://127.0.0.1.example.invalid:9000",
            "http://127.0.0.1:9000@192.0.2.10:9000",
            "http://user@127.0.0.1:9000",
            "http://user:password@127.0.0.1:9000",
            "http://127.0.0.1:9000/",
            "http://127.0.0.1:9000/path",
            "http://127.0.0.1:9000?query",
            "http://127.0.0.1:9000#fragment",
        ] {
            assert!(!is_loopback_origin(refused), "{refused}");
        }
    }

    #[test]
    fn only_https_answers_without_control_characters_are_shown() {
        let good = "https://a.example.invalid/device?code=AB-CD";
        assert!(safe_to_show([good, ""], "AB-CD"));
        assert!(safe_to_show(["", good], ""));
        assert!(!safe_to_show(["", ""], "AB-CD"));
        for bad in [
            "http://a.example.invalid/device",
            "file:///etc/passwd",
            "\\\\host\\share\\run.exe",
            "javascript:alert(1)",
            "--help",
            "https://a.example.invalid/\u{1b}[2J",
            "https://a.example.invalid/\n",
        ] {
            assert!(!safe_to_show([bad, ""], "AB-CD"), "{bad:?}");
            assert!(!safe_to_show([good, bad], "AB-CD"), "{bad:?}");
        }
        assert!(!safe_to_show([good, ""], "AB\u{9b}CD"));
    }

    #[tokio::test]
    async fn device_code_answers_that_name_a_plain_http_url_are_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().fallback(|| async {
            let answer = r#"{"device_code":"d","user_code":"u","verification_uri":"http://a.example.invalid"}"#;
            ([("content-type", "application/json")], answer)
        });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = wreq::Client::builder().no_proxy().build().unwrap();

        let kimi = crate::kimi_auth::DeviceFlow::new(client.clone(), "kimi.com", "d");
        let error = kimi.with_oauth_host(&base).request_device_code().await.unwrap_err();
        assert!(String::from_utf8_lossy(&error.body).contains(UNSAFE_ANSWER));
        let meta = crate::meta_auth::MetaAuth::new(client.clone()).with_auth_host(&base);
        assert!(meta.start_device_flow().await.unwrap_err().contains(UNSAFE_ANSWER));
        let xai = crate::xai_auth::XaiAuth::new(client);
        let asked = xai.request_device_code(&format!("{base}/device"), &base).await;
        let error = asked.unwrap_err();
        assert!(String::from_utf8_lossy(&error.body).contains(UNSAFE_ANSWER));
        server.abort();
    }

    #[tokio::test]
    async fn a_request_head_over_the_limit_is_refused_and_the_next_one_served() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener, |head: &[u8]| head.len().to_string()));
        let ask = |request: Vec<u8>| async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            client.write_all(&request).await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            answer
        };
        assert!(ask(vec![b'a'; MAX_HEAD]).await.starts_with("HTTP/1.1 431 "));
        let mut whole = vec![b'a'; MAX_HEAD - 4];
        whole.extend_from_slice(b"\r\n\r\n");
        assert_eq!(ask(whole).await, MAX_HEAD.to_string());
        server.abort();
    }
}
