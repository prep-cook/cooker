//! Dialing the upstream websocket.

use super::*;

/// `dialXAIWebsocket`: a rejected upgrade is `xaiStatusErr(status, body)`. The capture
/// records a rejected upgrade (any handshake response, including a 101 gorilla refuses) as
/// an HTTP attempt and any other failure as a `dial` error.
// ponytail: Go returns `xaiStatusErr(101, body)` for a 101 gorilla refuses; this keeps the
// plain handshake error, since a 101 status error has no sensible client response.
pub(super) async fn dial(
    client: &wreq::Client,
    target: &Target,
    headers: &HeaderMap,
    capture: &WsCapture,
) -> Result<(codex_ws::WebSocket, HeaderMap), ExecError> {
    match dial_once(client, target, headers).await {
        Ok(socket) => Ok(socket),
        Err(Dial::Rejected(rejected)) => {
            let Rejection {
                error,
                status,
                headers,
                body,
            } = *rejected;
            capture.rejection(status, &headers, &body);
            Err(error)
        }
        Err(Dial::Failed(error)) => {
            capture.error("dial", &error);
            Err(error)
        }
    }
}

/// A failed dial: a handshake response gorilla rejects, or any other failure.
enum Dial {
    Rejected(Box<Rejection>),
    Failed(ExecError),
}

/// A handshake response gorilla rejects: the returned error and the response.
struct Rejection {
    error: ExecError,
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

async fn dial_once(
    client: &wreq::Client,
    target: &Target,
    headers: &HeaderMap,
) -> Result<(codex_ws::WebSocket, HeaderMap), Dial> {
    // Go's xAI dialer is gorilla's with `EnableCompression`, like the Codex one, and the
    // socket joins the same pool type, so both dial through codex_ws's upgrade.
    let mut headers = headers.clone();
    let key = codex_ws::offer_compression(&mut headers);
    let builder = client.websocket(&target.url).headers(headers).accept_key(key.clone());
    let attempt = async {
        let mut res = builder.send().await.map_err(|e| {
            Dial::Failed(plain(format!(
                "xai websockets executor: dial failed: {}",
                crate::upstream::transport_text(&e)
            )))
        })?;
        let status = res.status().as_u16();
        let handshake = res.headers().clone();
        if status != 101 {
            let inner = std::mem::replace(&mut *res, wreq::Response::from(http::Response::new(Vec::<u8>::new())));
            let mut body = Vec::new();
            let mut stream = inner.bytes_stream();
            while let Some(Ok(chunk)) = stream.next().await {
                body.extend_from_slice(&chunk[..chunk.len().min(MAX_HANDSHAKE_BODY - body.len())]);
                if body.len() >= MAX_HANDSHAKE_BODY {
                    break;
                }
            }
            // Go marks the upstream attempt on a dial error; here the upstream headers do
            // (the server's `upstream_attempted`).
            let mut error = response::status_error(status, &body);
            crate::upstream::attach_headers(&mut error, handshake.clone());
            return Err(Dial::Rejected(Box::new(Rejection {
                error,
                status,
                headers: handshake,
                body,
            })));
        }
        let socket = codex_ws::upgrade(&mut res, &key, &handshake).await.map_err(|e| {
            let error = match e {
                codex_ws::UpgradeError::Handshake => plain("xai websockets executor: websocket handshake failed"),
                codex_ws::UpgradeError::Compression => {
                    plain("xai websockets executor: websocket: invalid compression negotiation")
                }
            };
            Dial::Rejected(Box::new(Rejection {
                error,
                status,
                headers: handshake.clone(),
                body: Vec::new(),
            }))
        })?;
        Ok((socket, handshake))
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, attempt)
        .await
        .unwrap_or_else(|_| Err(Dial::Failed(plain("xai websockets executor: handshake timed out"))))
}
