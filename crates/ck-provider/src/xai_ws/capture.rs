//! Request and response capture of a websocket turn.

use super::*;

// --- capture (RecordAPIWebsocket*) ------------------------------------------------------

/// The upstream WebSocket's capture: the request log Go builds once per turn (`wsReqLog`)
/// and the events of its socket. A no-op without an observer.
pub(super) struct WsCapture {
    sink: CaptureSink,
    pub(super) url: String,
    headers: Vec<(String, String)>,
    pub(super) frame: Vec<u8>,
    auth_id: String,
    auth_label: String,
    auth_type: &'static str,
    auth_value: String,
}

impl WsCapture {
    pub(super) fn new(
        usage: &UsageSink,
        credential: &Credential,
        url: &str,
        headers: &HeaderMap,
        frame: &[u8],
    ) -> Self {
        let sink = usage.capture().clone();
        if !sink.enabled() {
            // Nothing reads the fields without an observer: keep no copy of the frame.
            return Self {
                sink,
                url: String::new(),
                headers: Vec::new(),
                frame: Vec::new(),
                auth_id: String::new(),
                auth_label: String::new(),
                auth_type: "",
                auth_value: String::new(),
            };
        }
        let (auth_type, auth_value) = crate::registry::dynamic::account_info(credential);
        Self {
            headers: crate::openai_compat_http::header_pairs(headers),
            sink,
            url: url.to_owned(),
            frame: frame.to_vec(),
            auth_id: credential.id.clone(),
            auth_label: credential.label.clone(),
            auth_type,
            auth_value,
        }
    }

    fn log<'a>(
        &'a self,
        url: &'a str,
        method: &'a str,
        headers: &'a [(String, String)],
        body: &'a [u8],
    ) -> UpstreamRequest<'a> {
        UpstreamRequest {
            url,
            method,
            headers,
            body,
            provider: crate::xai::PROVIDER,
            auth_id: &self.auth_id,
            auth_label: &self.auth_label,
            auth_type: self.auth_type,
            auth_value: &self.auth_value,
        }
    }

    /// `RecordAPIWebsocketRequest`.
    pub(super) fn request(&self) {
        if self.sink.enabled() {
            self.sink.record(CaptureEvent::WebsocketRequest(self.log(
                &self.url,
                "WEBSOCKET",
                &self.headers,
                &self.frame,
            )));
        }
    }

    /// `RecordAPIWebsocketUpgradeRejection`: an HTTP attempt (`websocketUpgradeRequestLog`:
    /// GET on the http(s) URL, no body, Connection and Upgrade defaulted).
    pub(super) fn rejection(&self, status: u16, headers: &HeaderMap, body: &[u8]) {
        if !self.sink.enabled() {
            return;
        }
        let url = upgrade_url(&self.url);
        let mut request_headers = self.headers.clone();
        for (name, value) in [("Connection", "Upgrade"), ("Upgrade", "websocket")] {
            if !request_headers.iter().any(|(n, v)| n == name && !v.trim().is_empty()) {
                request_headers.retain(|(n, _)| n != name);
                request_headers.push((name.to_owned(), value.to_owned()));
            }
        }
        self.sink
            .record(CaptureEvent::Request(self.log(&url, "GET", &request_headers, &[])));
        let response_headers = crate::openai_compat_http::header_pairs(headers);
        self.sink
            .record(CaptureEvent::ResponseMetadata(status, &response_headers));
        self.sink.record(CaptureEvent::ResponseChunk(body));
    }

    /// `recordAPIWebsocketHandshake` for a newly dialed socket.
    pub(super) fn handshake(&self, headers: &HeaderMap) {
        if self.sink.enabled() {
            let pairs = crate::openai_compat_http::header_pairs(headers);
            self.sink.record(CaptureEvent::WebsocketHandshake(101, &pairs));
        }
    }

    /// `RecordAPIWebsocketError`.
    pub(super) fn error(&self, stage: &str, error: &ExecError) {
        if self.sink.enabled() {
            self.sink.record(CaptureEvent::WebsocketError {
                stage,
                error: &String::from_utf8_lossy(&error.body),
            });
        }
    }

    /// `AppendAPIWebsocketResponse`.
    pub(super) fn response(&self, payload: &[u8]) {
        self.sink.record(CaptureEvent::WebsocketResponse(payload));
    }
}

/// `helps.WebsocketUpgradeRequestURL`: ws to http, wss to https.
fn upgrade_url(raw: &str) -> String {
    let raw = raw.trim();
    match raw.find(':') {
        Some(i) if raw[..i].eq_ignore_ascii_case("ws") => format!("http{}", &raw[i..]),
        Some(i) if raw[..i].eq_ignore_ascii_case("wss") => format!("https{}", &raw[i..]),
        _ => raw.to_owned(),
    }
}
