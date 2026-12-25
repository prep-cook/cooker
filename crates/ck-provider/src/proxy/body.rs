//! Request and response bodies: timing, counting and reading.

use super::*;

/// How much of a timed request body the client is handed at a time. The client takes
/// the next piece while its write buffer holds less than 408 KiB (wreq's HTTP/1.1
/// limit), so the last piece marks the body as handed over once all but under 472 KiB
/// went to the socket.
pub(super) const BODY_PIECE: usize = 64 << 10;

/// A timed request body for hop `hop`: the same bytes and exact length as a plain one,
/// in [`BODY_PIECE`] pieces of the same buffer, reporting [`UpstreamStage::Connected`]
/// when the client first asks for it and [`UpstreamStage::BodySent`] when it takes the
/// last piece.
pub(super) struct TimedBody {
    pub(super) rest: Bytes,
    pub(super) len: u64,
    pub(super) asked: bool,
    pub(super) hop: u32,
    pub(super) timing: UsageSink,
}

impl TimedBody {
    pub(super) fn new(body: Bytes, timing: UsageSink, hop: u32) -> Self {
        Self {
            len: body.len() as u64,
            rest: body,
            asked: false,
            hop,
            timing,
        }
    }
}

impl http_body::Body for TimedBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        if !std::mem::replace(&mut this.asked, true) {
            this.timing.upstream_stage(UpstreamStage::Connected { hop: this.hop });
        }
        if this.rest.is_empty() {
            return std::task::Poll::Ready(None);
        }
        let piece = this.rest.split_to(this.rest.len().min(BODY_PIECE));
        if this.rest.is_empty() {
            this.timing.upstream_stage(UpstreamStage::BodySent {
                hop: this.hop,
                bytes: this.len,
            });
        }
        std::task::Poll::Ready(Some(Ok(http_body::Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.rest.len() as u64)
    }
}

/// A timed response body: reports [`UpstreamStage::FirstByte`] at its first bytes and
/// [`UpstreamStage::BodyRead`] when it ends or is dropped.
pub(super) struct Counted<S> {
    pub(super) inner: S,
    pub(super) bytes: u64,
    pub(super) done: bool,
    pub(super) timing: UsageSink,
}

impl<S> Counted<S> {
    pub(super) fn new(inner: S, timing: UsageSink) -> Self {
        Self {
            inner,
            bytes: 0,
            done: false,
            timing,
        }
    }

    pub(super) fn finish(&mut self) {
        if !std::mem::replace(&mut self.done, true) {
            self.timing
                .upstream_stage(UpstreamStage::BodyRead { bytes: self.bytes });
        }
    }
}

impl<S: futures_util::Stream<Item = std::io::Result<Bytes>> + Unpin> futures_util::Stream for Counted<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let item = std::task::ready!(self.inner.poll_next_unpin(cx));
        match &item {
            Some(Ok(chunk)) if !chunk.is_empty() => {
                if self.bytes == 0 {
                    self.timing.upstream_stage(UpstreamStage::FirstByte);
                }
                self.bytes += chunk.len() as u64;
            }
            None => self.finish(),
            Some(_) => {}
        }
        std::task::Poll::Ready(item)
    }
}

impl<S> Drop for Counted<S> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// `io.ReadAll` up to `limit` bytes; with `lossy`, a read error keeps what arrived
/// (Go's error paths ignore it).
pub async fn read_all(
    mut body: BoxStream<'static, Result<Bytes, ExecError>>,
    limit: usize,
    lossy: bool,
) -> Result<Bytes, ExecError> {
    let mut out = bytes::BytesMut::new();
    while out.len() < limit {
        match body.next().await {
            Some(Ok(chunk)) => out.extend_from_slice(&chunk[..chunk.len().min(limit - out.len())]),
            Some(Err(_)) if lossy => break,
            Some(Err(error)) => return Err(error),
            None => break,
        }
    }
    Ok(out.freeze())
}

/// Records a line [`lines`] yielded as a captured response chunk, with the `\n` the
/// scanner removed: chunks join as they are recorded, so each line stays on its own.
pub(crate) fn capture_line(capture: &crate::exec::CaptureSink, line: &[u8]) {
    if capture.logs_responses() {
        capture.record(crate::exec::CaptureEvent::ResponseChunk(&[line, b"\n"].concat()));
    }
}

/// `bufio.Scanner` with `ScanLines` and `Buffer(nil, max)`: one item per line without
/// its `\n`, a trailing `\r` dropped, the final unterminated line included, and
/// `bufio.ErrTooLong` when no newline falls within `max` bytes of a line's start (the
/// scanner's buffer never holds more). An I/O error ends the stream after the line
/// buffered before it, as `Scan` returns that last token before reporting `Err`.
// ponytail: the body's end (or error) is taken to arrive with its last bytes, as net/http
// returns EOF for a Content-Length body and gzip.Reader at its end; the stream cannot
// tell. When Go's reader reports the end on a read of its own, Go rejects an
// unterminated final line of exactly `max` bytes that this accepts.
pub fn lines(
    body: BoxStream<'static, Result<Bytes, ExecError>>,
    max: usize,
) -> BoxStream<'static, Result<Bytes, ExecError>> {
    struct State {
        body: BoxStream<'static, Result<Bytes, ExecError>>,
        /// Unconsumed input from the current line's start.
        buf: bytes::BytesMut,
        /// Bytes of `buf` already searched for a newline.
        scanned: usize,
        /// The reader ended (EOF or the error below).
        ended: bool,
        error: Option<ExecError>,
        finished: bool,
    }
    let drop_cr = |line: &[u8]| Bytes::copy_from_slice(line.strip_suffix(b"\r").unwrap_or(line));
    futures_util::stream::unfold(
        State {
            body,
            buf: bytes::BytesMut::new(),
            scanned: 0,
            ended: false,
            error: None,
            finished: false,
        },
        move |mut st| async move {
            if st.finished {
                return None;
            }
            loop {
                let window = st.buf.len().min(max);
                if let Some(pos) = st.buf[st.scanned.min(window)..window].iter().position(|b| *b == b'\n') {
                    let at = st.scanned.min(window) + pos;
                    let line = st.buf.split_to(at + 1);
                    st.scanned = 0;
                    return Some((Ok(drop_cr(&line[..at])), st));
                }
                st.scanned = window;
                // A full buffer without a newline: more data is too long, while a clean end
                // of the body makes it the final line. A read error leaves it unterminated,
                // so it is dropped and the error ends the lines.
                if st.buf.len() > max {
                    st.finished = true;
                    let error = ExecError::local(500, FailureScope::Request, "bufio.Scanner: token too long");
                    return Some((Err(error), st));
                }
                if st.ended {
                    if st.error.is_none() && !st.buf.is_empty() {
                        let line = st.buf.split();
                        st.scanned = 0;
                        return Some((Ok(drop_cr(&line)), st));
                    }
                    st.finished = true;
                    return st.error.take().map(|error| (Err(error), st));
                }
                match st.body.next().await {
                    Some(Ok(chunk)) => st.buf.extend_from_slice(&chunk),
                    Some(Err(error)) => {
                        st.ended = true;
                        st.error = Some(error);
                    }
                    None => st.ended = true,
                }
            }
        },
    )
    .boxed()
}
