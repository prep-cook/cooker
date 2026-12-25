//! Builds without the `pprof` feature: no symbolization and no CPU sampling.

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use tokio_util::task::TaskTracker;

use super::routes::text;

#[derive(Clone)]
pub(super) struct Jobs;

impl Jobs {
    pub(super) fn new(_: TaskTracker) -> Self {
        Self
    }

    /// Only the protocol's fixed first line; nothing is resolved.
    pub(super) async fn symbol(&self, _: Request) -> Response {
        text(StatusCode::OK, "num_symbols: 1\n")
    }

    pub(super) async fn profile(&self, _: Request) -> Response {
        text(
            StatusCode::NOT_IMPLEMENTED,
            "CPU profiling requires the ck-server/pprof build feature\n",
        )
    }
}
