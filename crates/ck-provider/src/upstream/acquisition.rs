use super::*;
use crate::exec::{ExecResponse, ResponseBody};
use crate::oauth::TOKEN_TIMEOUT;

/// Largest answer read whole, after decompression; the rest is never pulled off the socket.
const MAX_ANSWER: usize = 16 << 20;

/// Non-2xx responses become [`ExecError`]; event streams are framed; anything else is
/// buffered, cut at [`MAX_ANSWER`]. Decompression runs before framing and applies to
/// errors too.
pub(crate) async fn into_response(res: wreq::Response, login: bool) -> Result<ExecResponse, ExecError> {
    let status = res.status().as_u16();
    let mut headers = res.headers().clone();
    let encoding = content_encoding(&headers);
    let read = if login { login_read_error } else { read_error };
    let body = decode(
        res.bytes_stream().map(|r| r.map_err(std::io::Error::other)),
        &encoding,
        read,
    )
    .await
    .map_err(|error| match error {
        DecodeError::Read(_, source) if login => login_read_error(source),
        _ => decode_error(),
    })?;
    headers.remove(http::header::CONTENT_ENCODING);
    headers.remove(http::header::CONTENT_LENGTH);
    if !(200..300).contains(&status) {
        let body = read_bounded(body, MAX_ERROR_BODY).await?;
        return Err(ExecError {
            status,
            scope: token_scope(status),
            retry_after: retry_after(&headers),
            headers: Box::new(headers),
            body,
            direct: false,
            addon: None,
            upstream: true,
            stream_failure: None,
            reported_error: None,
        });
    }
    let is_sse = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let body = if is_sse {
        ResponseBody::Stream(framed(body))
    } else {
        let bytes = read_bounded(body, MAX_ANSWER).await?;
        ResponseBody::Buffered(bytes)
    };
    Ok(ExecResponse { status, headers, body })
}

// This exchange prepares credentials, so a rate limit applies across models.
pub(crate) fn token_scope(status: u16) -> FailureScope {
    if status == 429 {
        FailureScope::Credential
    } else {
        scope_for(status)
    }
}

fn login_read_error(error: std::io::Error) -> ExecError {
    match error.get_ref().and_then(|cause| cause.downcast_ref::<wreq::Error>()) {
        Some(error) if error.is_timeout() => ExecError::local(502, FailureScope::Transport, TOKEN_TIMEOUT),
        Some(_) => ExecError::local(502, FailureScope::Transport, "OAuth transport failed"),
        None => decode_error(),
    }
}
