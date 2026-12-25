//! The mock Anthropic upstream, plain HTTP on loopback.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;

#[derive(Clone, Copy)]
pub struct Seen {
    pub head: Instant,
    pub done: Instant,
}

#[derive(Default)]
pub struct Mock {
    pub conns: AtomicUsize,
    pub setups: Mutex<Vec<Duration>>,
    pub seen: Mutex<HashMap<u64, Seen>>,
}

const SSE: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_bench\",\"type\":\"message\",",
    "\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,",
    "\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"cache_creation_input_tokens\":0,",
    "\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

fn marker(body: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(body).ok()?;
    let at = text.find("lat-req-")? + 8;
    let digits: String = text[at..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

pub async fn serve_mock(listener: tokio::net::TcpListener, mock: Arc<Mock>) {
    loop {
        let (tcp, _) = listener.accept().await.unwrap();
        // Setup time starts here, after the TCP connect completed (not measured).
        let accepted = Instant::now();
        tcp.set_nodelay(true).unwrap();
        let mock = mock.clone();
        tokio::spawn(async move {
            mock.conns.fetch_add(1, Ordering::Relaxed);
            mock.setups.lock().unwrap().push(accepted.elapsed());
            serve_conn(tcp, mock).await;
        });
    }
}

async fn serve_conn<I>(io: I, mock: Arc<Mock>)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let mock = mock.clone();
        async move {
            let head = Instant::now();
            let body = axum::body::to_bytes(axum::body::Body::new(req.into_body()), usize::MAX)
                .await
                .unwrap_or_default();
            let done = Instant::now();
            if let Some(id) = marker(&body) {
                mock.seen.lock().unwrap().insert(id, Seen { head, done });
            }
            let response_body = if marker(&body) == Some(0) {
                // The text block is opened first: the proxy refuses a delta without one.
                let start_end = SSE.find("event: content_block_delta").unwrap();
                axum::body::Body::from_stream(futures_util::stream::unfold(0, move |n| async move {
                    let chunk = if n == 0 {
                        Bytes::from_static(&SSE.as_bytes()[..start_end])
                    } else {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Bytes::from_static(b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"tick\"}}\n\n")
                    };
                    Some((Ok::<_, Infallible>(chunk), n + 1))
                }))
            } else {
                axum::body::Body::from(SSE)
            };
            let response = hyper::Response::builder()
                .header("content-type", "text/event-stream")
                .header("request-id", "req_bench")
                .body(response_body)
                .unwrap();
            Ok::<_, Infallible>(response)
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(io), service)
        .await;
}
