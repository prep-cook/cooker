//! Endpoint URLs.

use super::*;

pub(crate) fn normalized_location(location: &str) -> &str {
    match location.trim() {
        "" => DEFAULT_LOCATION,
        loc if loc.eq_ignore_ascii_case("global") => "global",
        loc => loc,
    }
}

pub(crate) fn regional_base(location: &str) -> String {
    match location {
        "global" => DEFAULT_API_KEY_BASE.into(),
        loc @ ("us" | "eu") => format!("https://aiplatform.{loc}.rep.googleapis.com"),
        loc => format!("https://{loc}-aiplatform.googleapis.com"),
    }
}

/// The Google publisher's model collection URL, without a trailing slash.
pub(crate) fn models_url(auth: &Auth) -> String {
    match auth {
        // `vertexAPIKeyModelsURL` (Go 2d7f5377): a base holding `/publishers/` is the
        // full models prefix; otherwise `/v1` is added unless the base ends in a
        // version segment such as `/v1beta1`.
        Auth::ApiKey { base, .. } => {
            let base = base.trim().trim_end_matches('/');
            let base = if base.is_empty() { DEFAULT_API_KEY_BASE } else { base };
            if base.contains("/publishers/") {
                return base.to_owned();
            }
            let version = if ends_in_version(base) {
                String::new()
            } else {
                format!("/{API_VERSION}")
            };
            format!("{base}{version}/publishers/google/models")
        }
        Auth::ServiceAccount { project, location, .. } => {
            let location = normalized_location(location);
            format!(
                "{}/{API_VERSION}/projects/{project}/locations/{location}/publishers/google/models",
                regional_base(location)
            )
        }
    }
}

/// `vertexAPIVersionSuffix`: the last path segment is `v`, then lower-case letters,
/// digits, `_` or `-`, with at least one digit.
pub(crate) fn ends_in_version(base: &str) -> bool {
    let seg = &base[base.rfind('/').map_or(0, |i| i + 1)..];
    let Some(rest) = seg.strip_prefix('v') else {
        return false;
    };
    rest.bytes().any(|c| c.is_ascii_digit())
        && rest
            .bytes()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c == b'_' || c == b'-')
}

/// `http.NewRequestWithContext`'s URL parse. Go builds the request before the token
/// exchange, so a URL it rejects fails without contacting the token endpoint. A URL
/// its transport refuses (no host, or a scheme other than http and https) passes here;
/// the caller refuses it before the exchange too.
pub(crate) fn check_url(url: &str) -> Result<(), ExecError> {
    crate::endpoint_url::new_request(url)?;
    if crate::endpoint_url::transport_refusal(url).is_some() {
        return Ok(());
    }
    // The shared client's own URL check (`proxy::send`), before the token exchange too.
    url::Url::parse(url).map_err(|_| ExecError::local(500, FailureScope::Request, "invalid upstream URL"))?;
    Ok(())
}
