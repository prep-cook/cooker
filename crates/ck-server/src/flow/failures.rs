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
        codec::Error::Storage(error) => stored(&error),
        _ => {
            tracing::error!(target: "ck_dispatch", %error, "request ingress defect");
            ExecError::local(500, FailureScope::Request, "stream.producer_lost")
        }
    };
    Failure::Exec(error)
}

/// A destination refusal: neutral for the credential, which selection already excluded.
pub(super) fn skip(error: &codec::Error) -> ExecError {
    let reason = match error {
        codec::Error::Schema => "the destination's schema refused the request",
        codec::Error::MaxTokensRequired => "max_tokens is required",
        _ => "the destination does not support the request",
    };
    ExecError::local(400, FailureScope::Request, reason)
}

/// A resource failure or defect stops the request; any other attempt failure goes to the
/// error policy.
pub(super) fn failed(error: ExecError, lease: Lease) -> Ran {
    let stops = error.scope == FailureScope::Request
        && error.headers.is_empty()
        && matches!(
            (error.status, &error.body[..]),
            (503, b"stream.storage_exhausted")
                | (410, b"stream.gone")
                | (500, b"stream.producer_lost")
                | (499 | 503, b"stream.cancelled" | b"stream.shutdown")
        );
    if stops {
        Ran::Stop(error, lease)
    } else {
        Ran::Failed(error, lease, None, None)
    }
}

/// A stream store failure before commitment.
pub(super) fn stored(error: &ck_stream::Error) -> ExecError {
    match error {
        ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        ck_stream::Error::Gone => ExecError::local(410, FailureScope::Request, "stream.gone"),
        _ => defective(),
    }
}

/// A request-side codec failure before anything was sent.
pub(super) fn codec_stop(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(error) => stored(&error),
        _ => defective(),
    }
}

/// The row of a stream that already has `terminal`.
pub(super) fn ended(terminal: Terminal) -> ExecError {
    match terminal {
        // ponytail: the client status of a cancel or shutdown before commitment is not
        // specified; 499 and 503 name them.
        Terminal::Cancelled | Terminal::ClientDisconnected => {
            ExecError::local(499, FailureScope::Request, "stream.cancelled")
        }
        Terminal::Shutdown => ExecError::local(503, FailureScope::Request, "stream.shutdown"),
        Terminal::Gone => stored(&ck_stream::Error::Gone),
        Terminal::StorageExhausted => stored(&ck_stream::Error::StorageExhausted),
        // A complete answer that gave the client nothing ended before its first payload: the
        // upstream's failure, which fails over.
        Terminal::Done => classify::empty_stream(),
        Terminal::UpstreamError | Terminal::ProducerLost => defective(),
    }
}

/// Whether the attempt's own client or a shutdown stopped it, by the errors of [`ended`].
pub(super) fn owner_stopped(error: &ExecError) -> bool {
    !error.upstream && matches!(&error.body[..], b"stream.cancelled" | b"stream.shutdown")
}

/// A gateway defect: 500, never failed over.
pub(super) fn defective() -> ExecError {
    ExecError::local(500, FailureScope::Request, "stream.producer_lost")
}

/// A producer panic: 502, an attempt failure that may fail over.
pub(super) fn producer_lost() -> ExecError {
    ExecError::local(502, FailureScope::Transport, "stream.producer_lost")
}

/// The failure of an attempt whose egress returned before its first deliverable byte, from
/// the reason and the producer's settled outcome.
pub(super) fn uncommitted_error(
    reason: Uncommitted,
    settled: Result<Result<(), ExecError>, oneshot::error::RecvError>,
) -> ExecError {
    match (reason, settled) {
        (Uncommitted::Codec(codec::Error::Storage(error)), _) => stored(&error),
        (Uncommitted::Codec(_), _) => defective(),
        (_, Err(_)) => defective(),
        (_, Ok(Err(error))) => error,
        (Uncommitted::Terminal(terminal), Ok(Ok(()))) => ended(terminal),
        (Uncommitted::Error, Ok(Ok(()))) => defective(),
    }
}
