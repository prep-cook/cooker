use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

/// Answers each connection with `answer(request path)`.
async fn serve(answer: impl Fn(&str) -> String + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut part = [0; 1024];
                let n = socket.read(&mut part).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&part[..n]);
            }
            let request = String::from_utf8_lossy(&request);
            let path = request.split(' ').nth(1).unwrap_or_default();
            socket.write_all(answer(path).as_bytes()).await.unwrap();
        }
    });
    base
}

fn ok() -> String {
    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into()
}

fn redirect(location: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

#[tokio::test]
async fn redirects_stay_on_the_approved_origin() {
    let other = serve(|_| ok()).await;
    let elsewhere = format!("{other}/catalog");
    let base = serve(move |path| match path {
        "/relative" => redirect("/catalog"),
        "/away" => redirect(&elsewhere),
        "/loop" => redirect("/loop"),
        _ => ok(),
    })
    .await;
    assert_eq!(read_remote(&format!("{base}/relative")).await, Ok(b"{}".to_vec()));
    assert_eq!(read_remote(&format!("{base}/away")).await, Err(ReadError::Redirect));
    assert_eq!(read_remote(&format!("{base}/loop")).await, Err(ReadError::Request));
}
