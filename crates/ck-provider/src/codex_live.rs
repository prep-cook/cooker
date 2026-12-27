//! Codex live calls (internal/client/codex/live): the WebRTC SDP bootstrap request to the
//! ChatGPT realtime calls endpoint, its sideband and standard Realtime WebSockets, and
//! hangup.
//!
//! Request shaping and upstream framing live here. The server owns routes, client
//! secrets and call state.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::credential::Credential;
use crate::exec::{CaptureEvent, CaptureSink, ExecError, UpstreamRequest};
use crate::gostr::{GoStr, quote as go_quote, trim_space};
use crate::json::{self as gj, GoValue, Kind};
use crate::mime::{MediaType, parse_media_type};
use bytes::Bytes;
use ck_config::Config;
use http::HeaderMap;
use wreq::ws::message as up;

use crate::codex::CodexExecutor;
use crate::codex_request::{self as request, View};
use crate::exec_session::{Close, Frame, FrameSink, LiveUpstream};
use crate::meta_wire::{check_valid, fold, kind_name};
use crate::proxy::{self, GoHeaders, Route, Upstream, canonical_header};

mod sdp;
pub use sdp::{
    ModelCarrier, apply_client_secret, codex_model, model_from_json, prepare, redact_sdp, replace_sdp, request_sdp,
    response_sdp, rewrite_model,
};
use sdp::{field_is, marshal_raw_map, trim, unmarshal_raw_map};
mod urls;
pub use urls::{Sideband, call_id_from_location, direct_url, http_base, http_url, sideband_url, valid_call_id};
mod session;
pub use session::{
    SecretRequest, SessionError, bearer_token, client_secret_lifetime, decode_secret_request,
    normalize_client_secret_session, session_response, session_update,
};

/// `upstreamCallURL`.
pub const CALL_URL: &str = "https://chatgpt.com/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas";
/// `defaultSidebandAPIBaseURL`: sideband, standard Realtime WebSocket and hangup.
pub const API_BASE: &str = "wss://api.openai.com/v1";
/// `defaultLiveModel`.
pub const DEFAULT_MODEL: &str = "gpt-live-1-codex";
/// `defaultStandardRealtimeModel`.
pub const DEFAULT_STANDARD_MODEL: &str = "gpt-realtime";
/// `maxBodySize`: call requests, upstream responses and rejected handshakes.
pub const MAX_BODY: usize = 16 << 20;
/// Largest relayed WebSocket message.
// ponytail: gorilla streams messages of any size; tungstenite buffers whole messages, so
// 16 MiB (Go's body cap) bounds per-connection memory. Raise it if a client needs more.
pub const MAX_WS_MESSAGE: usize = MAX_BODY;
/// gorilla keeps at most 1 KiB of a rejected handshake's body.
const MAX_HANDSHAKE_BODY: usize = 1024;
// ponytail: Go's sideband dialer has no handshake timeout (request cancellation only);
// a fixed bound keeps a stalled upstream from holding the call claim forever.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// `liveProtocolHeaders`: client headers forwarded to every live upstream request.
pub const PROTOCOL_HEADERS: [&str; 9] = [
    "OpenAI-Alpha",
    "X-Session-Id",
    "Session-Id",
    "Thread-Id",
    "Originator",
    "OpenAI-Safety-Identifier",
    "OpenAI-Organization",
    "OpenAI-Project",
    "X-Oai-Attestation",
];

/// Where live requests go. Tests point both at local mocks.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub call_url: String,
    /// WebSocket base (`ws`/`wss`); hangup uses its HTTP form.
    pub api_base: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            call_url: CALL_URL.into(),
            api_base: API_BASE.into(),
        }
    }
}

/// A call request on its way upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub body: Vec<u8>,
    pub content_type: String,
    pub model: String,
}

/// `protocolHeaders`: the forwarded client headers, canonical names, every value.
pub fn protocol_headers(client: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in PROTOCOL_HEADERS {
        for value in client.get_all(name) {
            out.push((
                canonical_header(name),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            ));
        }
    }
    out
}

/// `directRealtimeHeaders`: no `OpenAI-Alpha`, and `Originator` defaults to Codex Desktop.
pub fn direct_headers(client: &HeaderMap) -> Vec<(String, String)> {
    let mut out = protocol_headers(client);
    out.retain(|(name, _)| name != "Openai-Alpha");
    if out
        .iter()
        .find(|(name, _)| name == "Originator")
        .is_none_or(|(_, v)| v.is_empty())
    {
        out.retain(|(name, _)| name != "Originator");
        out.push(("Originator".into(), "Codex Desktop".into()));
    }
    out
}

/// `readLimitedBody` outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyError {
    /// More than [`MAX_BODY`] bytes.
    TooLarge,
    /// The read failed after the returned bytes; the transport's error.
    Read(String),
}

impl std::fmt::Display for BodyError {
    /// Go's error text (`errBodyTooLarge`, or the read error).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::TooLarge => f.write_str("Codex live request body too large"),
            BodyError::Read(text) => f.write_str(text),
        }
    }
}

/// `readLimitedBody`: at most `MAX_BODY` bytes, keeping what arrived on error.
pub async fn read_limited(upstream: Upstream) -> (Vec<u8>, Option<BodyError>) {
    use futures_util::StreamExt;
    let mut body = upstream.body;
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(chunk) => {
                out.extend_from_slice(&chunk[..chunk.len().min(MAX_BODY + 1 - out.len())]);
                if out.len() > MAX_BODY {
                    out.truncate(MAX_BODY);
                    return (out, Some(BodyError::TooLarge));
                }
            }
            // The shared client's text: it withholds transport causes, which can name
            // credential-bearing URLs.
            Err(e) => {
                return (
                    out,
                    Some(BodyError::Read(String::from_utf8_lossy(&e.body).into_owned())),
                );
            }
        }
    }
    (out, None)
}

/// A connected upstream WebSocket.
pub struct LiveSocket {
    pub socket: wreq::ws::WebSocket,
    /// The subprotocol the upstream selected.
    pub protocol: Option<String>,
    pub status: u16,
    pub headers: HeaderMap,
}

impl LiveSocket {
    /// Both halves of the open socket as a live session (`crate::exec_session`): messages pass in
    /// either direction with their opcode and payload unchanged; ping and pong stay inside the
    /// transport. The upstream messages end after a close frame, or without one when the
    /// connection is lost.
    pub fn into_session(self) -> LiveUpstream<SocketSink> {
        use futures_util::StreamExt;
        let (sink, stream) = self.socket.split();
        let frames = stream
            .scan(false, |closed, message| {
                if *closed {
                    return std::future::ready(None);
                }
                let frame = match message {
                    Ok(up::Message::Text(text)) => Some(Frame::Text(Bytes::from(text))),
                    Ok(up::Message::Binary(data)) => Some(Frame::Binary(data)),
                    Ok(up::Message::Ping(_) | up::Message::Pong(_)) => None,
                    Ok(up::Message::Close(close)) => {
                        *closed = true;
                        Some(Frame::Close(close.map(|close| Close {
                            code: u16::from(close.code),
                            reason: Bytes::from(close.reason),
                        })))
                    }
                    Err(_) => return std::future::ready(None),
                };
                std::future::ready(Some(frame))
            })
            .filter_map(std::future::ready)
            .boxed();
        LiveUpstream {
            sink: SocketSink(sink),
            frames,
        }
    }
}

/// The client-to-upstream half of a live session on an upstream WebSocket.
pub struct SocketSink(futures_util::stream::SplitSink<wreq::ws::WebSocket, up::Message>);

impl FrameSink for SocketSink {
    async fn send(&mut self, frame: Frame) -> Result<(), ExecError> {
        use futures_util::SinkExt;
        let failed = |message: &str| ExecError::local(502, crate::exec::FailureScope::Transport, message);
        let message = match frame {
            Frame::Text(text) => {
                up::Message::Text(up::Utf8Bytes::try_from(text).map_err(|_| failed("text message is not UTF-8"))?)
            }
            Frame::Binary(data) => up::Message::Binary(data),
            Frame::Close(close) => {
                let close = up::Message::Close(close.map(|close| up::CloseFrame {
                    code: close.code.into(),
                    // A close reason that is not UTF-8 is dropped rather than sent invalid.
                    reason: up::Utf8Bytes::try_from(close.reason).unwrap_or_default(),
                }));
                // After the upstream's own close the transport refuses another; closing the
                // sink then flushes the transport's echo of the upstream's close instead.
                let _ = self.0.send(close).await;
                return self
                    .0
                    .close()
                    .await
                    .map_err(|_| failed("upstream live socket close failed"));
            }
        };
        self.0
            .send(message)
            .await
            .map_err(|_| failed("upstream live socket write failed"))
    }
}

/// A failed upstream WebSocket dial.
#[derive(Debug)]
pub struct DialError {
    /// The handshake response when the upstream answered.
    pub response: Option<Box<HandshakeResponse>>,
    /// The status of a refusal before dialling (Go's status error from
    /// `PrepareHttpRequest`); never an upstream answer.
    pub status: Option<u16>,
    pub message: String,
}

/// A non-101 handshake answer, its body capped like gorilla's.
#[derive(Debug)]
pub struct HandshakeResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// The credential and client context of one live upstream exchange.
pub struct LiveTarget<'a> {
    pub credential: &'a Credential,
    pub cfg: &'a Config,
    /// The downstream request headers (custom-header `$` variables read them).
    pub client: &'a HeaderMap,
    /// The request's session, for `$CPA-SESSION-ID`.
    pub session: Option<String>,
    /// The request log's upstream capture (Go's `helps.Record*` calls). The live
    /// sockets pass none: Go writes no request log for GET requests.
    pub capture: CaptureSink,
}

impl LiveTarget<'_> {
    fn view(&self) -> View<'_> {
        View::for_request(self.credential, self.cfg).with_session(self.session.clone())
    }

    /// `RecordAPIRequest` as live.go and capabilities.go call it: provider `codex`, the
    /// selected credential and `headersForLogging`.
    fn record_post(&self, url: &str, headers: &[(String, String)], body: &[u8]) {
        if !self.capture.enabled() {
            return;
        }
        let (auth_type, auth_value) = crate::registry::dynamic::account_info(self.credential);
        let headers = logged_headers(headers);
        self.capture.record(CaptureEvent::Request(UpstreamRequest {
            url,
            method: "POST",
            headers: &headers,
            body,
            provider: "codex",
            auth_id: &self.credential.id,
            auth_label: &self.credential.label,
            auth_type,
            auth_value: &auth_value,
        }));
    }
}

/// `headersForLogging`: an attestation token is logged as `[REDACTED]`.
fn logged_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let attestation = |name: &str| canonical_header(name) == "X-Oai-Attestation";
    if !headers
        .iter()
        .find(|(n, _)| attestation(n))
        .is_some_and(|(_, v)| !v.is_empty())
    {
        return headers.to_vec();
    }
    let mut out: Vec<(String, String)> = headers.iter().filter(|(n, _)| !attestation(n)).cloned().collect();
    out.push(("X-Oai-Attestation".into(), "[REDACTED]".into()));
    out
}

impl CodexExecutor {
    /// Test hook: where live calls, sidebands and hangups go.
    pub fn with_live_endpoints(mut self, call_url: impl Into<String>, api_base: impl Into<String>) -> Self {
        self.live = Endpoints {
            call_url: call_url.into(),
            api_base: api_base.into(),
        };
        self
    }

    pub fn live_endpoints(&self) -> &Endpoints {
        &self.live
    }

    /// `setAccountHeader` then the Codex `PrepareRequest`: bearer from the API key or
    /// access token, then operator `header:` attributes.
    fn live_credential_headers(
        view: &View<'_>,
        client: &HeaderMap,
        mut headers: Vec<(String, String)>,
    ) -> Vec<(String, String)> {
        fn set(headers: &mut Vec<(String, String)>, name: &str, value: String) {
            let name = canonical_header(name);
            headers.retain(|(n, _)| *n != name);
            headers.push((name, value));
        }
        if let Some(account) = view.credential.str("account_id").filter(|a| !trim(a).is_empty()) {
            set(&mut headers, "Chatgpt-Account-Id", account.to_owned());
        }
        if trim(view.token).is_empty() {
            headers.retain(|(n, _)| n != "Authorization");
        } else {
            set(&mut headers, "Authorization", format!("Bearer {}", view.token));
        }
        for (name, value) in request::custom_headers(view, client) {
            set(&mut headers, &name, value);
        }
        headers
    }

    /// One live HTTP request (`authManager.HttpRequest` with the Codex executor): Go's
    /// client for the URL (Chrome TLS for chatgpt.com) through the credential's proxy,
    /// redirects followed like `http.Client.Do`.
    pub async fn live_post(
        &self,
        target: &LiveTarget<'_>,
        url: &str,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> Result<Upstream, ExecError> {
        // `PrepareRequest`: Sign in with ChatGPT needs its token.
        crate::codex_siwc::require_token(target.credential)?;
        let view = target.view();
        let headers = Self::live_credential_headers(&view, target.client, headers);
        target.record_post(url, &headers, &body);
        let mut go = GoHeaders::new();
        for (name, value) in headers {
            go.add_raw(&name, value);
        }
        let route = |next: &url::Url| {
            Ok(Route {
                client: self
                    .transport
                    .for_url(next.as_str(), &view.proxy, view.chatgpt_keep_alive, view.handshake),
                order: None,
            })
        };
        let sent = proxy::send_routed(&route, url, go, body, None, None).await;
        if let Err(e) = &sent {
            // `RecordAPIResponseError` on a transport failure.
            target
                .capture
                .record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&e.body)));
        }
        sent
    }

    /// Dials a live WebSocket with Go's standard dialer rules (credential or global
    /// proxy, else the environment's) and the client's subprotocols.
    pub async fn live_websocket(
        &self,
        target: &LiveTarget<'_>,
        url: &str,
        headers: Vec<(String, String)>,
        protocols: Vec<String>,
    ) -> Result<LiveSocket, DialError> {
        // `PrepareHttpRequest`: Sign in with ChatGPT needs its token (Go's 401).
        if let Err(error) = crate::codex_siwc::require_token(target.credential) {
            return Err(DialError {
                response: None,
                status: Some(error.status),
                message: String::from_utf8_lossy(&error.body).into_owned(),
            });
        }
        let view = target.view();
        let mut map = HeaderMap::new();
        for (name, value) in Self::live_credential_headers(&view, target.client, headers) {
            if let (Ok(name), Ok(value)) = (
                http::HeaderName::try_from(name.as_str()),
                http::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                map.append(name, value);
            }
        }
        let fail = |message: &str| DialError {
            response: None,
            status: None,
            message: message.into(),
        };
        // gorilla's dialer offers the client's subprotocols as one header and accepts
        // whatever the upstream selects, or none; wreq's own negotiation rejects both
        // cases, so the offer goes out as a plain header and the answer is read here.
        if !protocols.is_empty()
            && let Ok(value) = http::HeaderValue::from_bytes(protocols.join(", ").as_bytes())
        {
            map.insert(http::header::SEC_WEBSOCKET_PROTOCOL, value);
        }
        let builder = self
            .transport
            .standard(&view.proxy)
            .websocket(url)
            .headers(map)
            .max_frame_size(MAX_WS_MESSAGE)
            .max_message_size(MAX_WS_MESSAGE);
        let attempt = async {
            let mut res = builder
                .send()
                .await
                .map_err(|e| fail(&crate::upstream::transport_text(&e)))?;
            let status = res.status().as_u16();
            let headers = res.headers().clone();
            if status != 101 {
                use futures_util::StreamExt;
                let inner = std::mem::replace(&mut *res, wreq::Response::from(http::Response::new(Vec::<u8>::new())));
                let mut stream = inner.bytes_stream();
                let mut body = Vec::new();
                while body.len() < MAX_HANDSHAKE_BODY {
                    match stream.next().await {
                        Some(Ok(chunk)) => {
                            body.extend_from_slice(&chunk[..chunk.len().min(MAX_HANDSHAKE_BODY - body.len())])
                        }
                        _ => break,
                    }
                }
                return Err(DialError {
                    response: Some(Box::new(HandshakeResponse { status, headers, body })),
                    status: None,
                    message: "websocket: bad handshake".into(),
                });
            }
            let protocol = res
                .headers_mut()
                .remove(http::header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|p| p.to_str().ok().map(str::to_owned))
                .filter(|p| !p.is_empty());
            let socket = res
                .into_websocket()
                .await
                .map_err(|_| fail("websocket: bad handshake"))?;
            Ok(LiveSocket {
                socket,
                protocol,
                status,
                headers,
            })
        };
        tokio::time::timeout(HANDSHAKE_TIMEOUT, attempt)
            .await
            .unwrap_or_else(|_| Err(fail("websocket: handshake timed out")))
    }
}

/// Go `mime/multipart.Reader` and `textproto.readMIMEHeader` over a body already in
/// memory, as `multipartCallRequest` walks it: `NextPart` then `io.ReadAll(part)`.
// ponytail: based on ck-server's management multipart reader (the most Go-accurate of
// the three in the tree) plus `NextPart`'s quoted-printable decoding and header limits.
// Consolidate the copies when an owner is free.
mod form;

#[cfg(test)]
#[path = "codex_live_tests.rs"]
mod tests;
