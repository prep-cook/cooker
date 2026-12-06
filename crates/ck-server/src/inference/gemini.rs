//! Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/gemini.rs
//! Gemini actions under `/v1beta`, using the shared inference flow.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use ck_provider::{codec::Operation, exec::Caller};

use crate::Runtime;
use crate::flow::{self, Protocol};
use crate::http::body_limit::Limit;

pub(crate) async fn action(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Path(action): Path<String>,
    headers: HeaderMap,
    limit: Limit,
    req: Request,
) -> Response {
    let action = action.trim_start_matches('/');
    let Some((model, action)) = action.split_once(':').filter(|(_, action)| !action.contains(':')) else {
        return crate::http::errors::gemini(404, "Not Found");
    };
    let (operation, stream) = match action {
        "generateContent" => (Operation::Generate, false),
        "streamGenerateContent" => (Operation::Generate, true),
        "countTokens" => (Operation::CountTokens, false),
        // The baseline extracted the body before distinguishing supported actions.
        // For an unknown action, keep its read refusal without opening an attempt.
        _ => {
            return match Bytes::from_request(req, &()).await {
                Ok(_) => ().into_response(),
                Err(rejection) => {
                    let (status, reason) = super::claude::read_error(&rejection);
                    crate::http::errors::gemini(status, &reason)
                }
            };
        }
    };
    flow::handle(
        Protocol::Gemini { operation, stream },
        Some(model.to_owned()),
        rt,
        caller,
        headers,
        limit,
        req,
    )
    .await
}

pub(crate) async fn interactions() -> Response {
    crate::http::errors::interactions(
        501,
        "The Interactions API is not supported. Use generateContent or streamGenerateContent.",
    )
}

#[cfg(test)]
#[path = "gemini/tests.rs"]
mod tests;
