// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/images/mod.rs
//! OpenAI Images, xAI images and Codex `image_generation` tool events (§5.19-5.20 of
//! INTERNAL-STREAM).
//!
//! Requests are position-backed documents like the speech and search codecs: [`Decoder`]
//! validates one JSON body, [`from_form`] reads the E1 multipart document, and [`encode`] writes
//! one upstream body for a [`Destination`]. A control the destination cannot express fails with
//! [`Error::Unsupported`](crate::codec::Error::Unsupported) before any byte is produced; unknown
//! members reach only a destination of their own protocol (§3.7).
//!
//! Responses publish one media lifetime per image and one `image.result` operation per finished
//! image, with the response's single usage snapshot first. [`Ingress`] reads buffered JSON (OpenAI,
//! xAI) and SSE (OpenAI streaming, Codex tool events); [`Egress`] writes buffered JSON or SSE, so
//! one canonical stream serves both client forms. Executors, routes and credentials stay with
//! E6 and E7.

pub mod request;

mod request_multipart;
pub mod response;

pub use request::{Decoder, Destination, Mode, RequestFailure, check, encode, retrieve, retrieved_job};
pub use response::{Deferred, Ingress, Wire};

/// Refuse a malformed job ID before selecting a route or publishing its document.
pub fn validate_job_id(job: &str) -> super::Result<()> {
    const MAX_JOB_ID: usize = 256;
    if job.trim().is_empty() || job.len() > MAX_JOB_ID {
        Err(super::Error::Schema)
    } else {
        Ok(())
    }
}
