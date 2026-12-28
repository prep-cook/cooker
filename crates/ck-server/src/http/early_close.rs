//! Tell HTTP/1 clients when an unread request body prevents connection reuse.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::{HeaderValue, Version, header};
use axum::middleware::Next;
use axum::response::Response;
use http_body::{Frame, SizeHint};

pub(crate) async fn advertise(request: Request, next: Next) -> Response {
    if !matches!(request.version(), Version::HTTP_10 | Version::HTTP_11) || request.body().is_end_stream() {
        return next.run(request).await;
    }
    let complete = Arc::new(AtomicBool::new(false));
    let mut response = next
        .run(request.map(|body| {
            Body::new(Tracked {
                body,
                complete: complete.clone(),
            })
        }))
        .await;
    // The transport may close rather than drain an unread body. Advertise that before
    // the response goes out, without polling the body on behalf of a refusal.
    if !complete.load(Ordering::Relaxed) && !response.status().is_informational() {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

struct Tracked {
    body: Body,
    complete: Arc<AtomicBool>,
}

impl HttpBody for Tracked {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        match &result {
            Poll::Ready(None) => self.complete.store(true, Ordering::Relaxed),
            Poll::Ready(Some(Ok(frame))) if frame.is_trailers() || self.body.is_end_stream() => {
                self.complete.store(true, Ordering::Relaxed);
            }
            _ => {}
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
