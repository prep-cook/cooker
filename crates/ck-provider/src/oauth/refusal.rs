//! What is kept of a token endpoint's error answer: never the upstream's text, only a known
//! error code and, where only a person can end the refusal, fixed words of our own.

use serde_json::Value;

use crate::exec::ExecError;

/// The error text for a token endpoint that answered with an error status.
pub(super) const HTTP_FAILURE: &str = "Claude OAuth acquisition failed";

/// The refresh token expired or was revoked.
pub const SIGN_IN_AGAIN: &str = "sign in again";
/// The renewal failure of a Copilot credential whose GitHub token was refused.
pub const GITHUB_REFUSED: &str = "copilot: GitHub refused the sign-in (sign in again)";
/// The upstream holds the account; a new sign-in does not lift that.
pub const ACCOUNT_ON_HOLD: &str = "account on hold";

/// The whole `error_description` sentences, in lower case and without a leading "the",
/// that say the refresh token is dead.
const DEAD_TOKEN: [&str; 6] = [
    "refresh token expired",
    "refresh token has expired",
    "refresh token has expired or been revoked",
    "refresh token revoked",
    "refresh token has been revoked",
    "refresh token not found or invalid",
];

/// The safe text of the error answer `body`, sent with `status`. The known error code stays,
/// so logs and the invalid_grant backoff see it.
pub(super) fn failure_text(status: u16, body: &[u8]) -> String {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    let mut text = HTTP_FAILURE.to_owned();
    if let Some(code) = error_code(&value) {
        text = format!("{text}: {code}");
    }
    if let Some(why) = cause(status, &value) {
        text = format!("{text} ({why})");
    }
    text
}

const GRANT_FAILURE: &str = "token refresh failed";

/// Only a known grant code can leave the token endpoint. An ambiguous invalid grant
/// affects backoff, but does not by itself stop scheduled refreshes.
pub(crate) fn grant_failure(status: u16, body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?;
    let code = error
        .as_str()
        .or_else(|| error.get("code")?.as_str())
        .or_else(|| error.get("type")?.as_str())?;
    if !matches!(
        code,
        "invalid_grant" | "refresh_token_reused" | "refresh_token_expired" | "refresh_token_invalidated"
    ) {
        return None;
    }
    let mut text = format!("{GRANT_FAILURE} with status {status}: {code}");
    if let Some(why) = cause(status, &value) {
        text = format!("{text} ({why})");
    }
    Some(text)
}

/// Why the exchange that failed with `error` cannot succeed until a person acts:
/// [`SIGN_IN_AGAIN`] or [`ACCOUNT_ON_HOLD`], as [`failure_text`], [`grant_failure`] or [`GITHUB_REFUSED`] says.
pub fn needs_person(error: &ExecError) -> Option<&'static str> {
    if error.body.as_ref() == GITHUB_REFUSED.as_bytes() {
        return Some(SIGN_IN_AGAIN);
    }
    let rest = error
        .body
        .strip_prefix(HTTP_FAILURE.as_bytes())
        .or_else(|| error.body.strip_prefix(GRANT_FAILURE.as_bytes()))?;
    [SIGN_IN_AGAIN, ACCOUNT_ON_HOLD]
        .into_iter()
        .find(|why| rest.ends_with(format!(" ({why})").as_bytes()))
}

/// The cause an error body names, when it is one that waiting cannot end. Only a whole
/// known description counts, as a part of one can speak of something else; after any other
/// the refresh is tried again.
fn cause(status: u16, value: &Value) -> Option<&'static str> {
    let field = |key: &str| value.get(key).and_then(Value::as_str);
    let code = field("error")?;
    if !matches!(status, 400 | 401 | 403) || !matches!(code, "invalid_grant" | "access_denied") {
        return None;
    }
    let description = field("error_description")?.to_ascii_lowercase();
    let sentence = description.strip_prefix("the ").unwrap_or(&description);
    let sentence = sentence.trim_end_matches('.');
    if sentence == "account_on_hold" {
        return Some(ACCOUNT_ON_HOLD);
    }
    (code == "invalid_grant" && DEAD_TOKEN.contains(&sentence)).then_some(SIGN_IN_AGAIN)
}

/// The OAuth error code of an error body (an RFC 6749 `error`, or an Anthropic API
/// `error.type`) when it is a [`known_error_code`].
fn error_code(value: &Value) -> Option<&'static str> {
    let error = value.get("error")?;
    known_error_code(error.as_str().or_else(|| error.get("type").and_then(Value::as_str))?)
}

/// `code` when it is a known OAuth error code (RFC 6749) or Anthropic API error type:
/// the only error codes a log may show. Anything else could be an echoed token.
pub fn known_error_code(code: &str) -> Option<&'static str> {
    const KNOWN: [&str; 15] = [
        // RFC 6749 section 5.2.
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
        "server_error",
        "temporarily_unavailable",
        // Anthropic API error types.
        "invalid_request_error",
        "authentication_error",
        "permission_error",
        "not_found_error",
        "rate_limit_error",
        "api_error",
        "overloaded_error",
    ];
    KNOWN.into_iter().find(|known| *known == code)
}
