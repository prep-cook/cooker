//! The failures of ingress and of an attempt before commitment.

use super::*;

/// What request ingress refused, in client wording.
pub(super) fn refused(error: codec::Error) -> Failure {
    let error = match error {
        codec::Error::Json
        | codec::Error::Utf8
        | codec::Error::DuplicateKey
        | codec::Error::Truncated
        | codec::Error::Schema
        | codec::Error::MaxTokensRequired
        | codec::Error::Unsupported => {
            ExecError::local(400, FailureScope::Request, format!("Invalid request: {error}"))
        }
        codec::Error::Limit | codec::Error::EventTooLarge => {
            ExecError::local(413, FailureScope::Request, format!("Invalid request: {error}"))
        }
        codec::Error::Storage(error) => ExecError::stored(&error),
        _ => {
            tracing::error!(target: "ck_dispatch", %error, "request ingress defect");
            defective()
        }
    };
    Failure::Exec(error)
}

/// A destination refusal: neutral for the credential, which selection already excluded.
pub(super) fn skip(error: &codec::Error) -> ExecError {
    let reason = match error {
        codec::Error::UnsupportedClientFormat => {
            return ExecError::local(400, FailureScope::Request, format!("Invalid request: {error}"));
        }
        codec::Error::UnsupportedParameter(param) => {
            return ExecError::local(
                400,
                FailureScope::Request,
                serde_json::json!({
                    "error": {"message": error.to_string(), "param": param}
                })
                .to_string(),
            );
        }
        codec::Error::Schema => "the destination's schema refused the request",
        codec::Error::MaxTokensRequired => "max_tokens is required",
        _ => "the destination does not support the request",
    };
    ExecError::local(400, FailureScope::Request, reason)
}

/// A resource failure or defect stops the request; any other attempt failure goes to the
/// error policy.
pub(super) fn failed(error: ExecError, lease: Lease) -> Ran {
    match error.stream_failure {
        None | Some(StreamFailure::ProducerPanic) => Ran::Failed(error, lease, None),
        Some(_) => Ran::Stop(error, lease),
    }
}

/// A request-side codec failure before anything was sent.
pub(super) fn codec_stop(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(error) => ExecError::stored(&error),
        _ => defective(),
    }
}

/// The row of a stream that already has `terminal`.
pub(super) fn ended(terminal: Terminal) -> ExecError {
    match terminal {
        Terminal::Cancelled | Terminal::ClientDisconnected => ExecError::stream(StreamFailure::Cancelled),
        Terminal::Shutdown => ExecError::stream(StreamFailure::Shutdown),
        Terminal::Gone => ExecError::stream(StreamFailure::Gone),
        Terminal::StorageExhausted => ExecError::stream(StreamFailure::StorageExhausted),
        // A complete answer that gave the client nothing ended before its first payload: the
        // upstream's failure, which fails over.
        Terminal::Done => classify::empty_stream(),
        Terminal::UpstreamError | Terminal::ProducerLost => defective(),
    }
}

/// Whether the attempt's own client or a shutdown stopped it, by the errors of [`ended`].
pub(super) fn owner_stopped(error: &ExecError) -> bool {
    matches!(
        error.stream_failure,
        Some(StreamFailure::Cancelled | StreamFailure::Shutdown)
    )
}

/// A gateway defect: 500, never failed over.
pub(super) fn defective() -> ExecError {
    ExecError::stream(StreamFailure::Defect)
}

/// A producer panic: 502, an attempt failure that may fail over.
pub(super) fn producer_lost() -> ExecError {
    ExecError::stream(StreamFailure::ProducerPanic)
}

/// The failure of an attempt whose egress returned before its first deliverable byte, from
/// the reason and the producer's settled outcome.
pub(super) fn uncommitted_error(
    reason: Uncommitted,
    settled: Result<Result<(), ExecError>, oneshot::error::RecvError>,
) -> ExecError {
    match (reason, settled) {
        (Uncommitted::Codec(codec::Error::Storage(error)), _) => ExecError::stored(&error),
        (Uncommitted::Codec(_), _) => defective(),
        (_, Err(_)) => defective(),
        (_, Ok(Err(error))) => error,
        (Uncommitted::Terminal(terminal), Ok(Ok(()))) => ended(terminal),
        (Uncommitted::Error, Ok(Ok(()))) => defective(),
    }
}
