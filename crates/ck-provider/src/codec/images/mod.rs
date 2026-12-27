//! OpenAI Images, xAI images and Codex `image_generation` tool events.
//!
//! Requests are position-backed documents like the speech and search codecs: [`Decoder`]
//! validates one JSON body, [`from_form`] reads the multipart document, and [`encode`] writes
//! one upstream body for a [`Destination`]. A control the destination cannot express fails with
//! [`Error::Unsupported`](crate::codec::Error::Unsupported) before any byte is produced; unknown
//! members reach only a destination of their own protocol.
//!
//! Responses publish one media lifetime per image and one `image.result` operation per finished
//! image, with the response's usage snapshot first; of the reports an event stream repeats with
//! its images, only a larger one is published again. [`Ingress`] reads buffered JSON (OpenAI,
//! xAI) and SSE (OpenAI streaming, Codex tool events); [`Egress`] writes buffered JSON or SSE, so
//! one canonical stream serves both client forms. Executors, routes and credentials are outside
//! this module.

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
