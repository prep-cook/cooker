//! The text of a failed sign-in, with what upstream sent cut out.

use ck_provider::exec::ExecError;

/// Go `oauthSessionErrorWithCause`.
pub(super) fn with_cause(message: &str, cause: &str) -> String {
    match redact_upstream(cause).trim() {
        "" => message.to_owned(),
        detail => format!("{message}: {detail}"),
    }
}

/// Cuts upstream-supplied text from a login failure cause: a response body after its
/// status, an OAuth error description after its error code, and a decoder diagnostic
/// (which quotes response values) after its `parse ...` context. Go keeps them, but
/// they can carry tokens. The earliest boundary wins: upstream text follows it.
fn redact_upstream(cause: &str) -> String {
    let mut cut: Option<(usize, String)> = None;
    let mut consider = |at: usize, kept: String| {
        if cut.as_ref().is_none_or(|(i, _)| at < *i) {
            cut = Some((at, kept));
        }
    };
    for marker in ["with status ", "(HTTP "] {
        if let Some(i) = cause.find(marker) {
            let start = i + marker.len();
            let mut end = start + cause[start..].bytes().take_while(u8::is_ascii_digit).count();
            if marker == "(HTTP " && cause[end..].starts_with(')') {
                end += 1;
            }
            consider(i, cause[..end].to_owned());
        }
    }
    for marker in [
        "error from authorization server: ",
        "device token error: ",
        "OAuth error: ",
    ] {
        if let Some(i) = cause.find(marker) {
            let start = i + marker.len();
            let code: String = cause[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .take(64)
                .collect();
            consider(i, format!("{}{code}", &cause[..start]));
        }
    }
    if let Some(i) = cause.find("parse ")
        && let Some(j) = cause[i..].find(": ")
    {
        consider(i, cause[..i + j].to_owned());
    }
    cut.map_or_else(|| cause.to_owned(), |(_, kept)| kept)
}

pub(super) fn exec_text(e: &ExecError) -> String {
    String::from_utf8_lossy(&e.body).into_owned()
}

/// Only locally chosen causes may reach a session or the log.
pub(super) enum LoginFailure {
    Http(u16),
    Transport,
    Timeout,
    InvalidResponse,
}

pub(super) fn failed_step(provider: &'static str, message: &'static str, failure: LoginFailure) -> String {
    let cause = match failure {
        LoginFailure::Http(status) => format!("HTTP {status}"),
        LoginFailure::Transport => "transport failure".into(),
        LoginFailure::Timeout => "timed out".into(),
        LoginFailure::InvalidResponse => "invalid response".into(),
    };
    tracing::warn!(provider, step = message, %cause, "sign-in failed");
    format!("{message}: {cause}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_causes_drop_upstream_bodies_and_descriptions() {
        for (cause, want) in [
            (
                r#"xai device token request failed with status 500: {"access_token":"sentinel"}"#,
                "xai device token request failed with status 500",
            ),
            (
                "xai device token error: invalid_grant: sentinel-description",
                "xai device token error: invalid_grant",
            ),
            ("xai device token error: weird", "xai device token error: weird"),
            (
                "meta device flow failed (HTTP 401): sentinel-body",
                "meta device flow failed (HTTP 401)",
            ),
            (
                "meta auth: error from authorization server: server_error: sentinel",
                "meta auth: error from authorization server: server_error",
            ),
            ("kimi: OAuth error: bad_code - sentinel", "kimi: OAuth error: bad_code"),
            ("kimi: OAuth error: sentinel$token!", "kimi: OAuth error: sentinel"),
            ("xai device code expired", "xai device code expired"),
            // A later marker inside the description must not decide the cut.
            (
                "kimi: OAuth error: invalid_grant - SENTINEL with status 500",
                "kimi: OAuth error: invalid_grant",
            ),
            (
                "xai device token error: x: SENTINEL (HTTP 500)",
                "xai device token error: x",
            ),
            // Decoder diagnostics quote response values.
            (
                r#"failed to parse token response: invalid type: string "SENTINEL", expected i64"#,
                "failed to parse token response",
            ),
            (
                "xai device token: parse response: json: cannot unmarshal number 123456789012345678901234567890",
                "xai device token: parse response",
            ),
            (
                "meta auth: parse mint response: number 99999999999999999999",
                "meta auth: parse mint response",
            ),
        ] {
            assert_eq!(redact_upstream(cause), want);
        }
        assert_eq!(
            with_cause(
                "Authentication failed",
                "kimi: device code request failed with status 400: body"
            ),
            "Authentication failed: kimi: device code request failed with status 400"
        );
    }
}
