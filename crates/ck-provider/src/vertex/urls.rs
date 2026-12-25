//! Endpoint URLs.

use super::*;

/// `normalizeVertexOpenAPIRequest`: the `<publisher>/<model>` upstream model; the client
/// payload stays the payload-rule baseline.
pub(super) fn openapi_request(mut req: ExecRequest) -> ExecRequest {
    let normalized = vertex_openapi::normalize_model(&req.model);
    if normalized.is_empty() || normalized == req.model {
        return req;
    }
    if req.original_body.is_empty() && !req.body.is_empty() {
        req.original_body = req.body.clone();
    }
    req.model = normalized;
    req
}

/// Go 2d5351b3 `shouldExecuteVertexInteractions`: an Interactions client on a credential
/// that opted into the native API (`interactions` attribute true or 1, or a file's
/// `interactions` / `native_interactions`).
pub(super) fn native_interactions(credential: &Credential, source: Format) -> bool {
    if source != Format::Interactions {
        return false;
    }
    let attr = credential.attributes.get("interactions").map(|v| v.trim());
    // strings.EqualFold with "true": no letter of it has a non-ASCII fold partner but
    // the Kelvin sign, which "true" lacks.
    if attr.is_some_and(|v| v.go_eq_fold("true") || v == "1") {
        return true;
    }
    ["interactions", "native_interactions"]
        .iter()
        .any(|k| credential.metadata.get(*k) == Some(&Value::Bool(true)))
}

/// `vertexInteractionsURL`.
pub(super) fn interactions_url(base: &str, project: &str, stream: bool) -> String {
    let base = base.trim();
    let base = if base.is_empty() { DEFAULT_API_KEY_BASE } else { base }.trim_end_matches('/');
    let project = project.trim();
    let mut url = if project.is_empty() {
        format!("{base}/v1beta1/interactions")
    } else {
        format!("{base}/v1beta1/projects/{project}/locations/global/interactions")
    };
    if stream {
        url.push_str("?alt=sse");
    }
    url
}

/// `vertexBaseURL`.
fn regional_base(location: &str) -> String {
    match location.trim() {
        "" => format!("https://{DEFAULT_LOCATION}-aiplatform.googleapis.com"),
        "global" => DEFAULT_API_KEY_BASE.into(),
        loc @ ("us" | "eu") => format!("https://aiplatform.{loc}.rep.googleapis.com"),
        loc => format!("https://{loc}-aiplatform.googleapis.com"),
    }
}

pub(super) fn endpoint(auth: &Auth, model: &str, action: &str) -> String {
    format!("{}/{model}:{action}", models_url(auth))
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
        Auth::ServiceAccount { project, location, .. } => format!(
            "{}/{API_VERSION}/projects/{project}/locations/{location}/publishers/google/models",
            regional_base(location)
        ),
    }
}

/// `vertexAPIVersionSuffix`: the last path segment is `v`, then lower-case letters,
/// digits, `_` or `-`, with at least one digit.
fn ends_in_version(base: &str) -> bool {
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
/// its transport refuses (no host, or a scheme other than http and https) passes here
/// and fails at the send ([`g::send_captured`]).
pub(crate) fn check_url(url: &str) -> Result<(), ExecError> {
    crate::xai_url::new_request(url)?;
    if crate::xai_url::transport_refusal(url).is_some() {
        return Ok(());
    }
    // The shared client's own URL check (`proxy::send`), before the token exchange too.
    url::Url::parse(url).map_err(|_| ExecError::local(500, FailureScope::Request, "invalid upstream URL"))?;
    Ok(())
}
