use super::*;

/// One relayed frame as both harnesses record it.
#[derive(Debug, Clone, PartialEq)]
enum Frame {
    Text(String),
    Binary(Vec<u8>),
    /// A close frame's code; reasons differ only in the automatic close echo (gorilla
    /// echoes an empty reason, tungstenite the received one), so they are not compared.
    Close(u16),
    Gone,
}

fn frame(v: &Value) -> Frame {
    let data = v["data"].as_str().unwrap_or_default();
    match v["kind"].as_str().unwrap() {
        "text" => Frame::Text(data.into()),
        "binary" => Frame::Binary(data.as_bytes().to_vec()),
        "close" => Frame::Close(v["code"].as_u64().unwrap_or(1005) as u16),
        _ => Frame::Gone,
    }
}

#[derive(Default)]
struct WsSeen {
    target: String,
    headers: HeaderMap,
    received: Vec<Frame>,
}

#[derive(Default)]
struct WsMock {
    /// Requests to the calls endpoint: their Authorization and Chatgpt-Account-Id.
    created: Vec<(String, String)>,
    seen: Option<WsSeen>,
    done: Option<Arc<tokio::sync::Notify>>,
    /// Replies to the next text messages, one entry each, instead of the echo.
    script: std::collections::VecDeque<Vec<axum::extract::ws::Message>>,
}

type WsShared = Arc<Mutex<WsMock>>;

/// The Go harness's upstream: calls answer 201 with the `Thread-Id` as call ID; sockets
/// echo with `echo:`, close with 4001 on `upstream-close`, and reject marked targets.
/// Beyond Go's: `upstream-gone` drops the connection without a close, `flood` sends
/// megabyte messages until the connection fails, and a scripted reply replaces the echo.
async fn ws_upstream(
    State(mock): State<WsShared>,
    uri: Uri,
    headers: HeaderMap,
    ws: Result<axum::extract::ws::WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> axum::response::Response {
    use axum::extract::ws::Message;
    let header = |name: &str| {
        headers
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    };
    let Ok(ws) = ws else {
        mock.lock()
            .unwrap()
            .created
            .push((header("authorization"), header("chatgpt-account-id")));
        let location = format!("/v1/live/{}", header("thread-id"));
        return (
            StatusCode::CREATED,
            [("location", location.as_str()), ("content-type", "application/sdp")],
            "v=0",
        )
            .into_response();
    };
    let target = uri.to_string();
    for (marker, status, content_type, body) in [
        (
            "401",
            401,
            "application/json",
            r#"{"error":{"message":"token expired"}}"#,
        ),
        ("404", 404, "text/plain", "no such call"),
        ("429", 429, "application/json", r#"{"error":"slow"}"#),
    ] {
        if target.contains(&format!("-{marker}")) {
            return (
                StatusCode::from_u16(status).unwrap(),
                [
                    ("content-type", content_type),
                    ("x-request-id", &format!("up-{marker}")),
                    ("retry-after", "9"),
                    ("x-other", "dropped"),
                ],
                body.to_owned(),
            )
                .into_response();
        }
    }
    let offered: Vec<String> = header("sec-websocket-protocol")
        .split(',')
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    let mut ws = ws;
    if let Some(last) = offered.last().filter(|p| *p != "no-select") {
        ws.set_selected_protocol(last.parse().unwrap());
    }
    ws.on_upgrade(move |mut socket| async move {
        let mut record = WsSeen {
            target,
            headers,
            received: vec![],
        };
        loop {
            let message = match socket.recv().await {
                Some(Ok(message)) => message,
                _ => {
                    record.received.push(Frame::Gone);
                    break;
                }
            };
            let reply = match message {
                Message::Text(text) => {
                    record.received.push(Frame::Text(text.as_str().into()));
                    if text.as_str().contains("upstream-close") {
                        let close = axum::extract::ws::CloseFrame {
                            code: 4001,
                            reason: "bye".into(),
                        };
                        let _ = socket.send(Message::Close(Some(close))).await;
                        let next = socket.recv().await;
                        record.received.push(match next {
                            Some(Ok(Message::Close(f))) => Frame::Close(f.map_or(1005, |f| f.code)),
                            _ => Frame::Gone,
                        });
                        break;
                    }
                    if text.as_str().contains("upstream-gone") {
                        break;
                    }
                    if text.as_str().contains("flood") {
                        let chunk = Bytes::from(vec![0u8; 1 << 20]);
                        while socket.send(Message::Binary(chunk.clone())).await.is_ok() {}
                        break;
                    }
                    let script = mock.lock().unwrap().script.pop_front();
                    if let Some(replies) = script {
                        for reply in replies {
                            let _ = socket.send(reply).await;
                        }
                        continue;
                    }
                    Message::Text(format!("echo:{}", text.as_str()).into())
                }
                Message::Binary(data) => {
                    record.received.push(Frame::Binary(data.to_vec()));
                    let mut echo = b"echo:".to_vec();
                    echo.extend_from_slice(&data);
                    Message::Binary(echo.into())
                }
                Message::Close(f) => {
                    record.received.push(Frame::Close(f.map_or(1005, |f| f.code)));
                    break;
                }
                Message::Ping(_) | Message::Pong(_) => continue,
            };
            let _ = socket.send(reply).await;
        }
        let mut mock = mock.lock().unwrap();
        mock.seen = Some(record);
        if let Some(done) = mock.done.take() {
            done.notify_one();
        }
    })
}

#[path = "close.rs"]
mod close;
#[path = "golden.rs"]
mod golden;
#[path = "live.rs"]
mod live;
