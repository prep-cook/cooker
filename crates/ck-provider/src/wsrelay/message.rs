//! Relay frames and their payloads.

use super::*;

/// `wsrelay.Message`.
#[derive(Clone, Default, PartialEq)]
pub struct Message {
    pub id: String,
    pub kind: String,
    /// Go's `map[string]any`; `None` when absent or `null`.
    pub payload: Option<BTreeMap<String, GoValue>>,
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("payload", &crate::redact::MASK)
            .finish()
    }
}

impl Message {
    /// `conn.WriteJSON(msg)`: `id`, `type`, then a non-empty `payload` (keys sorted,
    /// HTML escaped), and the encoder's newline.
    pub fn encode(&self) -> String {
        let mut out = Vec::new();
        out.extend_from_slice(b"{\"id\":");
        gj::marshal_str(&mut out, self.id.as_bytes(), true);
        out.extend_from_slice(b",\"type\":");
        gj::marshal_str(&mut out, self.kind.as_bytes(), true);
        if let Some(payload) = self.payload.as_ref().filter(|p| !p.is_empty()) {
            out.extend_from_slice(b",\"payload\":");
            out.extend_from_slice(&GoValue::Object(payload.clone()).marshal());
        }
        out.extend_from_slice(b"}\n");
        String::from_utf8(out).unwrap_or_default()
    }

    /// `conn.ReadJSON(&msg)`: a `json.Decoder` reads the frame's first value into
    /// `Message`. Anything after that value is never read; any decoding error ends the
    /// session. Names match case-insensitively and a later member wins; `null` leaves a
    /// string as it was but clears the payload, and payload objects merge into one map,
    /// as Go's decoder does.
    pub fn decode(frame: &[u8]) -> Result<Self, String> {
        let start = frame
            .iter()
            .position(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
            .ok_or("EOF")?;
        let value = &frame[start..];
        if value.starts_with(b"null") {
            return Ok(Self::default());
        }
        if !value.starts_with(b"{") {
            meta_wire::check_valid(value)?;
            return Err("json: cannot unmarshal into Go value of type wsrelay.Message".into());
        }
        let value = &value[..meta_wire::object_end(value).ok_or("unexpected EOF")?];
        meta_wire::check_valid(value)?;
        let mut msg = Self::default();
        let mut error = None;
        gj::parse(value).each(|key, item| {
            let key = gj::go_unquote(key.raw()).unwrap_or_default();
            let field = ["id", "type", "payload"]
                .into_iter()
                .find(|name| *name == key)
                .or_else(|| {
                    ["id", "type", "payload"]
                        .into_iter()
                        .find(|name| meta_wire::fold(name) == meta_wire::fold(&key))
                });
            let result = match (field, item.kind) {
                // `null` resets a map to nil and leaves a string as it was.
                (Some("payload"), gj::Kind::Null) => {
                    msg.payload = None;
                    Ok(())
                }
                (None, _) | (Some(_), gj::Kind::Null) => Ok(()),
                (Some("id"), gj::Kind::String) => {
                    msg.id = gj::go_unquote(item.raw()).unwrap_or_default();
                    Ok(())
                }
                (Some("type"), gj::Kind::String) => {
                    msg.kind = gj::go_unquote(item.raw()).unwrap_or_default();
                    Ok(())
                }
                (Some("payload"), gj::Kind::Json) if item.is_object() => {
                    match GoValue::parse_f64(item.raw()).map(GoValue::into_object) {
                        Some(Ok(map)) => {
                            msg.payload.get_or_insert_with(BTreeMap::new).extend(map);
                            Ok(())
                        }
                        _ => Err("json: cannot unmarshal number into Go value of type float64".to_owned()),
                    }
                }
                (Some(name), _) => Err(format!(
                    "json: cannot unmarshal {} into Go struct field Message.{name}",
                    meta_wire::kind_name(&item)
                )),
            };
            if let Err(e) = result {
                error.get_or_insert(e);
            }
            true
        });
        error.map_or(Ok(msg), Err)
    }

    fn payload_str(&self, key: &str) -> Option<&str> {
        match self.payload.as_ref()?.get(key)? {
            GoValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// A float64 payload field as Go's `int(v)`.
    fn payload_int(&self, key: &str) -> Option<i64> {
        match self.payload.as_ref()?.get(key)? {
            GoValue::Number(n) => n.parse::<f64>().ok().map(|f| f as i64),
            _ => None,
        }
    }
}

/// An HTTP request carried over the relay (`wsrelay.HTTPRequest`). Headers keep Go's
/// canonical names, each with its values.
#[derive(Clone, Default)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, Vec<String>)>,
    pub body: Bytes,
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &crate::redact::url(&self.url))
            .field("headers", &crate::redact::MASK)
            .field("body", &self.body)
            .finish()
    }
}

impl HttpRequest {
    /// `encodeRequest`. `body` is a Go string, so invalid UTF-8 becomes U+FFFD per byte
    /// when marshaled; `sent_at` is the wall clock in RFC 3339 with nanoseconds.
    pub(super) fn payload(&self) -> BTreeMap<String, GoValue> {
        let headers = self
            .headers
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    GoValue::Array(v.iter().cloned().map(GoValue::String).collect()),
                )
            })
            .collect();
        BTreeMap::from([
            ("method".to_owned(), GoValue::String(self.method.clone())),
            ("url".to_owned(), GoValue::String(self.url.clone())),
            ("headers".to_owned(), GoValue::Object(headers)),
            ("body".to_owned(), GoValue::String(go_lossy(&self.body))),
            ("sent_at".to_owned(), GoValue::String(rfc3339_nano(chrono::Utc::now()))),
        ])
    }
}

/// An HTTP response from the relay (`wsrelay.HTTPResponse`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HttpResponse {
    pub status: i64,
    /// Canonical names with their values, in name order (Go's `http.Header`).
    pub headers: BTreeMap<String, Vec<String>>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub(super) fn succeeded(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The bytes this answer's body may hold when a successful one may hold `limit`.
    pub(super) fn body_limit(&self, limit: usize) -> usize {
        if self.succeeded() {
            limit
        } else {
            limit.min(MAX_ERROR_BODY)
        }
    }
}

/// One event of a streamed relay response (`wsrelay.StreamEvent`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamEvent {
    pub kind: String,
    pub payload: Vec<u8>,
    pub status: i64,
    pub headers: BTreeMap<String, Vec<String>>,
    pub error: Option<String>,
}

/// Each invalid UTF-8 byte becomes U+FFFD, as Go's `string` marshaling does.
fn go_lossy(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(std::iter::repeat_n('\u{FFFD}', chunk.invalid().len()));
    }
    out
}

/// Go's `time.RFC3339Nano`: fractional seconds without trailing zeros.
fn rfc3339_nano(t: chrono::DateTime<chrono::Utc>) -> String {
    let nanos = format!("{:09}", t.timestamp_subsec_nanos());
    let nanos = nanos.trim_end_matches('0');
    let fraction = if nanos.is_empty() {
        String::new()
    } else {
        format!(".{nanos}")
    };
    format!("{}{fraction}Z", t.format("%Y-%m-%dT%H:%M:%S"))
}

/// `decodeResponse`.
pub(super) fn decode_response(msg: &Message) -> HttpResponse {
    let Some(payload) = &msg.payload else {
        return HttpResponse {
            status: 502,
            ..HttpResponse::default()
        };
    };
    let mut resp = HttpResponse {
        status: msg.payload_int("status").unwrap_or(200),
        ..HttpResponse::default()
    };
    if let Some(GoValue::Object(headers)) = payload.get("headers") {
        for (key, raw) in headers {
            let name = crate::proxy::canonical_header(key);
            match raw {
                GoValue::Array(items) => {
                    for item in items {
                        if let GoValue::String(s) = item {
                            resp.headers.entry(name.clone()).or_default().push(s.clone());
                        }
                    }
                }
                GoValue::String(s) => {
                    resp.headers.insert(name, vec![s.clone()]);
                }
                _ => {}
            }
        }
    }
    if let Some(body) = msg.payload_str("body") {
        resp.body = body.as_bytes().to_vec();
    }
    resp
}

/// `decodeChunk`.
pub(super) fn decode_chunk(msg: &Message) -> Vec<u8> {
    msg.payload_str("data")
        .map(|d| d.as_bytes().to_vec())
        .unwrap_or_default()
}

/// `decodeError`.
pub(super) fn decode_error(msg: &Message) -> String {
    if msg.payload.is_none() {
        return "wsrelay: unknown error".into();
    }
    let message = msg
        .payload_str("error")
        .filter(|m| !m.is_empty())
        .unwrap_or("wsrelay: upstream error");
    format!("{message} (status={})", msg.payload_int("status").unwrap_or(0))
}

pub(super) fn terminal(kind: &str) -> bool {
    matches!(kind, HTTP_RESPONSE | ERROR | STREAM_END)
}
