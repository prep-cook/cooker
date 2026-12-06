use super::*;

/// [`written`], calling `on_failure` when the body is dropped before hyper took it (the
/// client went away first): part of Go's failed `c.Writer.Write`.
// ponytail: hyper takes the frame into its write buffer before the socket write, so a
// write that fails after that is not seen here and such a call lives until its sideband,
// hangup or expiry. Full parity needs a transport-level write result.
pub(super) fn tracked(
    status: u16,
    mut headers: HeaderMap,
    body: Vec<u8>,
    on_failure: Option<Box<dyn FnOnce() + Send>>,
) -> Response {
    if !headers.contains_key(header::CONTENT_TYPE) && !body.is_empty() {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(sniff(&body)));
    }
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = (status, axum::body::Body::new(TrackedBody::new(body, on_failure))).into_response();
    *response.headers_mut() = headers;
    response
}

/// A one-frame body that knows whether hyper took its frame. Up to 2048 bytes it has an
/// exact size (Content-Length); past that none, so it goes out chunked, as Go's
/// `bufferBeforeChunkingSize` does, without the framing layer buffering it.
pub(super) struct TrackedBody {
    data: Option<Bytes>,
    len: usize,
    on_failure: Option<Box<dyn FnOnce() + Send>>,
}

impl TrackedBody {
    pub(super) fn new(body: Vec<u8>, on_failure: Option<Box<dyn FnOnce() + Send>>) -> Self {
        let len = body.len();
        Self {
            data: (len > 0).then(|| Bytes::from(body)),
            len,
            // An empty body has nothing to fail on.
            on_failure: on_failure.filter(|_| len > 0),
        }
    }
}

impl http_body::Body for TrackedBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        let frame = this.data.take().map(|data| {
            this.on_failure = None;
            Ok(http_body::Frame::data(data))
        });
        std::task::Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_none()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        let remaining = self.data.as_ref().map_or(0, Bytes::len);
        if self.len <= 2048 {
            http_body::SizeHint::with_exact(remaining as u64)
        } else {
            let mut hint = http_body::SizeHint::new();
            hint.set_lower(remaining as u64);
            hint
        }
    }
}

impl Drop for TrackedBody {
    fn drop(&mut self) {
        if let Some(on_failure) = self.on_failure.take() {
            on_failure();
        }
    }
}

/// `http.DetectContentType` for what a live upstream returns.
// ponytail: HTML, XML, UTF BOMs and text-versus-binary only; Go also recognises images,
// audio, archives and fonts. SDP and JSON are text/plain in Go too.
pub(super) fn sniff(body: &[u8]) -> &'static str {
    let data = &body[..body.len().min(512)];
    if data.starts_with(b"\xFE\xFF") {
        return "text/plain; charset=utf-16be";
    }
    if data.starts_with(b"\xFF\xFE") {
        return "text/plain; charset=utf-16le";
    }
    if data.starts_with(b"\xEF\xBB\xBF") {
        return "text/plain; charset=utf-8";
    }
    let trimmed = &data[data
        .iter()
        .take_while(|b| matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' '))
        .count()..];
    const HTML: [&[u8]; 17] = [
        b"<!DOCTYPE HTML",
        b"<HTML",
        b"<HEAD",
        b"<SCRIPT",
        b"<IFRAME",
        b"<H1",
        b"<DIV",
        b"<FONT",
        b"<TABLE",
        b"<A",
        b"<STYLE",
        b"<TITLE",
        b"<B",
        b"<BODY",
        b"<BR",
        b"<P",
        b"<!--",
    ];
    for tag in HTML {
        if trimmed.len() > tag.len()
            && trimmed[..tag.len()].eq_ignore_ascii_case(tag)
            && matches!(trimmed[tag.len()], b' ' | b'>')
        {
            return "text/html; charset=utf-8";
        }
    }
    if trimmed.starts_with(b"<?xml") {
        return "text/xml; charset=utf-8";
    }
    if data.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    let binary = |b: &u8| matches!(b, 0x00..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F);
    if data.iter().any(binary) {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    }
}
