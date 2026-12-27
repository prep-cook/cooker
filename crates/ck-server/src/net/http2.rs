//! Serves one HTTP/2 connection, and ends it once no stream has used it for a while.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::response::Response;
use bytes::{Buf, Bytes};
use http_body::{Frame, SizeHint};
use hyper::body::Incoming;
use hyper::service::{Service, service_fn};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::listener::CLOSE_WITHIN;

/// Serves `io` until the client closes it, `stop` is cancelled or no stream was open for
/// `idle`. Streams in progress finish first. The server keeps Go's defaults where they are
/// visible to clients: 250 concurrent streams and no extended CONNECT (x/net http2
/// `defaultMaxStreams`, `disableExtendedConnectProtocol`).
// ponytail: other HTTP/2 settings (window sizes, frame and header-list limits) are
// hyper's defaults, not Go's.
pub(super) async fn serve<I, S>(io: I, service: S, idle: Duration, stop: CancellationToken) -> hyper::Result<()>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + 'static,
    S: Service<hyper::Request<Incoming>, Response = Response, Error = Infallible, Future: Send + 'static> + 'static,
{
    let streams = watch::Sender::new(0);
    let opened = streams.clone();
    let service = service_fn(move |request: hyper::Request<Incoming>| {
        let open = Open::new(&opened);
        let answer = service.call(request);
        async move { answer.await.map(|response| response.map(|body| Counted { body, open })) }
    });
    let connection = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
        .max_concurrent_streams(250)
        .serve_connection(io, service);
    tokio::pin!(connection);
    tokio::select! {
        result = &mut connection => return result,
        () = stop.cancelled() => {}
        () = unused(&streams, idle) => {}
    }
    connection.as_mut().graceful_shutdown();
    tokio::select! {
        result = &mut connection => result,
        // Hyper waits for the client to answer the GOAWAY; one that never does is dropped.
        () = unused(&streams, CLOSE_WITHIN) => Ok(()),
    }
}

/// Resolves once no stream has been open for `limit`.
async fn unused(streams: &watch::Sender<usize>, limit: Duration) {
    let mut streams = streams.subscribe();
    loop {
        // The caller holds a sender, so neither wait fails.
        let _ = streams.wait_for(|open| *open == 0).await;
        if tokio::time::timeout(limit, streams.changed()).await.is_err() {
            return;
        }
    }
}

/// Counts one stream as open until it drops.
struct Open(watch::Sender<usize>);

impl Open {
    fn new(streams: &watch::Sender<usize>) -> Arc<Self> {
        streams.send_modify(|open| *open += 1);
        Arc::new(Self(streams.clone()))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.send_modify(|open| *open -= 1);
    }
}

/// A response body whose stream is open until its last bytes are written: hyper drops the body
/// once it has read it, while the bytes can still wait for the client's flow-control window.
struct Counted {
    body: Body,
    open: Arc<Open>,
}

impl http_body::Body for Counted {
    type Data = Data;
    type Error = axum::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Data>, axum::Error>>> {
        let Self { body, open } = self.get_mut();
        Pin::new(body).poll_frame(cx).map_ok(|frame| {
            frame.map_data(|bytes| Data {
                bytes,
                _open: open.clone(),
            })
        })
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

struct Data {
    bytes: Bytes,
    _open: Arc<Open>,
}

impl Buf for Data {
    fn remaining(&self) -> usize {
        self.bytes.remaining()
    }

    fn chunk(&self) -> &[u8] {
        self.bytes.chunk()
    }

    fn advance(&mut self, count: usize) {
        self.bytes.advance(count);
    }
}
