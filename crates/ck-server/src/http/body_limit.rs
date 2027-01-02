//! `server.max-request-body-bytes`, Go v8.0.35 `maxRequestBodyBytesMiddleware`
//! (dd7b4334). Off by default. When set, a declared `Content-Length` over the limit is
//! refused before anything is read, and every other body ends in [`TooLarge`] as soon
//! as it passes the limit, so whoever reads it (request capture, handlers)
//! answers Go's 413 for its route.
use axum::extract::{FromRequestParts, Request, State};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use axum::body::{Body, Bytes, HttpBody};
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::Response;
use http_body::{Frame, SizeHint};

use crate::Runtime;

/// Go `http.MaxBytesError.Error()`.
pub(crate) const MESSAGE: &str = "http: request body too large";

/// The lowest limit for the management API, so that a limit set too low can be raised there.
pub(crate) const ADMIN_FLOOR: u64 = 1 << 20;

/// A body read stopped at the configured limit.
#[derive(Clone, Debug)]
pub(crate) struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(MESSAGE)
    }
}

impl std::error::Error for TooLarge {}

/// The limit the middleware applied to this request, `None` when off (Go stores it on
/// the request as `MaxRequestBodyBytesContextKey`). Readers use this value, never the
/// live config, so a reload during the request does not change it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limit(pub Option<u64>);

impl<S: Send + Sync> FromRequestParts<S> for Limit {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(parts.extensions.get::<Limit>().copied().unwrap_or_default())
    }
}

/// Whether `error`, or anything it wraps, is [`TooLarge`] (Go `errors.As(err, &maxBytesErr)`).
pub(crate) fn is_too_large(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if error.is::<TooLarge>() {
            return true;
        }
        next = error.source();
    }
    false
}

/// The middleware's own answer, and request capture's.
pub(crate) fn too_large() -> Response {
    let mut response = crate::http::respond::gin_json(413, format!(r#"{{"error":"{MESSAGE}"}}"#));
    response.extensions_mut().insert(TooLarge);
    response
}

/// Applies the limit to `app`, outside request capture (Go registers it before the
/// request-logging middleware). The limit is read from the current config per request.
pub fn layer(rt: &Arc<Runtime>, app: axum::Router) -> axum::Router {
    app.layer(axum::middleware::from_fn_with_state(rt.clone(), limit))
}

async fn limit(State(rt): State<Arc<Runtime>>, mut request: Request, next: Next) -> Response {
    let configured = rt.config().max_request_body_bytes();
    let admin = crate::observability::api::is_admin_path(request.uri().path());
    let max = if admin {
        configured.map(|limit| limit.max(ADMIN_FLOOR))
    } else if super::errors::anthropic_body_path(request.uri().path()) {
        Some(
            configured
                .unwrap_or(u64::MAX)
                .min(super::errors::ANTHROPIC_MAX_REQUEST_BYTES as u64),
        )
    } else {
        configured
    };
    let Some(max) = max else {
        return next.run(request).await;
    };
    let render = crate::observability::api::is_ai_path(request.uri().path())
        .then(|| super::errors::renderer(request.uri(), request.headers()));
    // Capture and handlers share this bound; a reload cannot change an in-flight read.
    let response = if request.body().size_hint().lower() > max {
        if admin {
            return crate::management::api::admin::body_too_large();
        }
        too_large()
    } else {
        request.extensions_mut().insert(Limit(Some(max)));
        next.run(request.map(|body| {
            Body::new(Capped {
                body,
                left: max,
                over: false,
            })
        }))
        .await
    };
    // Capture can reject before routing. Only its local limit marker is rewritten,
    // never an upstream 413 or a management response.
    if response.extensions().get::<TooLarge>().is_some()
        && let Some(render) = render
    {
        return render(413, MESSAGE);
    }
    response
}

/// Go `http.MaxBytesReader`: passes frames through until more than `left` bytes have
/// arrived. The frame that crosses the limit yields its permitted prefix (a slice, not a
/// copy), and every later poll fails. Nothing is buffered.
struct Capped {
    body: Body,
    left: u64,
    over: bool,
}

impl HttpBody for Capped {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if self.over {
            return Poll::Ready(Some(Err(axum::Error::new(TooLarge))));
        }
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        let Some(Ok(frame)) = frame else {
            return Poll::Ready(frame);
        };
        let Some(len) = frame.data_ref().map(|data| data.len() as u64) else {
            return Poll::Ready(Some(Ok(frame)));
        };
        if len <= self.left {
            self.left -= len;
            return Poll::Ready(Some(Ok(frame)));
        }
        self.over = true;
        let left = std::mem::take(&mut self.left) as usize;
        match frame.into_data() {
            Ok(data) if left > 0 => Poll::Ready(Some(Ok(Frame::data(data.slice(..left))))),
            _ => Poll::Ready(Some(Err(axum::Error::new(TooLarge)))),
        }
    }

    fn is_end_stream(&self) -> bool {
        !self.over && self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn frame(body: &mut Capped) -> Option<Result<Frame<Bytes>, axum::Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
    }

    /// The frame that crosses the limit yields its permitted prefix, then the error.
    #[tokio::test]
    async fn the_crossing_frame_keeps_its_permitted_prefix() {
        let frames =
            futures_util::stream::iter(["abc", "defgh", "ij"].map(|s| Ok::<_, std::io::Error>(Bytes::from(s))));
        let mut body = Capped {
            body: Body::from_stream(frames),
            left: 5,
            over: false,
        };
        let mut seen = Vec::new();
        let error = loop {
            match frame(&mut body).await {
                Some(Ok(frame)) => seen.push(frame.into_data().unwrap()),
                Some(Err(error)) => break error,
                None => panic!("the body ended without the limit error"),
            }
        };
        assert_eq!(seen, ["abc", "de"]);
        assert!(is_too_large(&error));
        assert!(matches!(frame(&mut body).await, Some(Err(_))), "the error is sticky");
    }

    #[tokio::test]
    async fn first_run_logs_an_oversized_declared_body_with_its_request_id() {
        use tower::ServiceExt as _;

        let config = "server: {max-request-body-bytes: 4}\n";
        let rt = crate::testing::runtime(config).await;
        let dir = tempfile::tempdir().unwrap();
        let management = crate::management::api::Management::with_options(
            rt.clone(),
            Arc::new(crate::store::config_store::ConfigStore::memory_with(config)),
            crate::management::api::Options {
                log_dir: Some(dir.path().into()),
                ..Default::default()
            },
        );
        let app = crate::routes::http_service(&rt, management.clone());
        let request = Request::post("/v1/messages")
            .header("content-length", "5")
            .body(Body::from("12345"))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), 413);
        let id = response.headers()["request-id"].to_str().unwrap();
        management.shutdown().await;
        let files = std::fs::read_dir(dir.path())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), 1);
        let log = std::fs::read(files[0].path()).unwrap();
        let facts: serde_json::Value = serde_json::from_slice(&log).unwrap();
        assert_eq!(facts["request_id"], id);
        assert_eq!(facts["status"], 413);
        assert_eq!(facts["attempts"], serde_json::json!([]));
    }

    /// `/admin` gets its own error format for the early refusal; other routes keep Go's.
    #[tokio::test]
    async fn a_declared_length_over_the_limit_answers_admin_in_its_format() {
        let rt = crate::testing::runtime("server: {max-request-body-bytes: 4}\n").await;
        let app = layer(&rt, axum::Router::new().fallback(|_: Bytes| async { "read" }));
        let mut app = crate::observability::api::router(&rt, app);
        let mut post = async |path: &str, length: usize| {
            let request = Request::post(path).body(Body::from(vec![b' '; length])).unwrap();
            tower_service::Service::call(&mut app, request).await.unwrap()
        };
        let floor = 1 << 20;
        for path in ["/admin/v0/server/latest-version", "/admin/v0/config/apply"] {
            assert_eq!(post(path, floor).await.status(), 200, "{path}");
        }
        let mut refused = async |path: &str, length: usize| {
            let response = post(path, length).await;
            assert_eq!(response.status(), 413, "{path}");
            let id = response.headers().get("x-request-id").cloned();
            let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
            (id, serde_json::from_slice::<serde_json::Value>(&body).unwrap())
        };
        for path in ["/admin/v0/server/latest-version", "/admin/v0/config/apply"] {
            let (id, admin) = refused(path, floor + 1).await;
            let id = id.expect("an id").to_str().unwrap().to_owned();
            assert!(uuid::Uuid::parse_str(&id).is_ok(), "{id}");
            assert_eq!(admin["errors"][0]["request_id"], id.as_str(), "{admin}");
            assert_eq!(
                admin["errors"][0]["title"], "the request body is over the limit",
                "{admin}"
            );
            assert_eq!(admin["errors"][0]["code"], "body_too_large", "{admin}");
            assert_eq!(admin["errors"][0]["status"], 413, "{admin}");
        }
        assert_eq!(refused("/management.html", 5).await.1["error"], MESSAGE);
    }
}
