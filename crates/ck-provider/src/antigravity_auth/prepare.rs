//! Refreshing and completing a credential before it is used.

use super::*;

/// What a failed token endpoint answer may show: its OAuth `error` code (or a Google
/// API error's `status`) when it is a short plain token, else nothing. Go shows the whole
/// body; a token endpoint is sent the authorization code, the refresh token and the
/// client secret, so its body stays out of errors, logs and client answers, as for the
/// other providers' sign-ins.
pub(super) fn token_error_code(body: &[u8]) -> Vec<u8> {
    let error = gj::get(body, "error");
    let code = if error.kind == gj::Kind::String {
        error.bytes().into_owned()
    } else {
        error.get("status").bytes().into_owned()
    };
    if code.len() <= 64
        && code
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
    {
        code
    } else {
        Vec::new()
    }
}

/// `HTTPStatusError` texts of the token exchange and user info calls.
pub(super) fn status_message(step: &str, status: u16, body: &[u8]) -> String {
    let body = String::from_utf8_lossy(crate::gostr::trim_space(body)).into_owned();
    if body.is_empty() {
        format!("{step}: request failed: status {status}")
    } else {
        format!("{step}: request failed: status {status}: {body}")
    }
}

/// `util.HideAPIKey` (on bytes, as Go): four bytes at each end of a value longer than
/// eight, two above four, one above two.
pub(super) fn hide(value: &str) -> String {
    let bytes = value.as_bytes();
    let keep = match bytes.len() {
        9.. => 4,
        5.. => 2,
        3.. => 1,
        _ => return value.to_owned(),
    };
    String::from_utf8_lossy(&[&bytes[..keep], b"...", &bytes[bytes.len() - keep..]].concat()).into_owned()
}

/// How long a rate limit answer says to wait: the longest believable delay among its
/// `Retry-After` header, `RetryInfo.retryDelay`, `ErrorInfo.metadata.quotaResetDelay`
/// (each also in snake_case) and the "after 1h2m3s" or "Resets in 1h2m3s" of its message
/// and localized messages. A delay that does not parse to its end, is negative or is longer
/// than `limit` is ignored.
pub(crate) fn parse_retry_delay(headers: &http::HeaderMap, body: &[u8], limit: Duration) -> Option<Duration> {
    // The whole word that follows, so that a duration with anything stuck to it is refused.
    static WORDED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?:after|resets in)\s+(\d\S*)").unwrap());
    let mut delays = Vec::new();
    let mut messages = vec![gj::get(body, "error.message").str().into_owned()];
    let details = gj::get(body, "error.details");
    if details.is_array() {
        for detail in details.array() {
            let fields = match &*detail.get("@type").str() {
                "type.googleapis.com/google.rpc.RetryInfo" => ["retryDelay", "retry_delay"],
                "type.googleapis.com/google.rpc.ErrorInfo" => {
                    ["metadata.quotaResetDelay", "metadata.quota_reset_delay"]
                }
                "type.googleapis.com/google.rpc.LocalizedMessage" => {
                    messages.push(detail.get("message").str().into_owned());
                    continue;
                }
                _ => continue,
            };
            delays.extend(fields.map(|field| detail.get(field).str().into_owned()));
        }
    }
    for message in messages {
        delays.extend(WORDED.captures_iter(&message.go_lower()).map(|c| {
            // Punctuation of the sentence around it is not part of the duration.
            c[1].trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).to_owned()
        }));
    }
    let header = headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| {
            let now = std::time::SystemTime::now();
            crate::quota::retry_after(raw, now)?.duration_since(now).ok()
        });
    delays
        .iter()
        .filter_map(|delay| u64::try_from(ck_config::parse_duration(delay)?).ok())
        .map(Duration::from_nanos)
        .chain(header)
        .filter(|delay| *delay <= limit)
        .max()
}

/// `antigravityProjectIDFromAuth`.
pub(crate) fn project_id(credential: &Credential) -> &str {
    credential.str("project_id").map(str::trim).unwrap_or_default()
}

/// `metaStringValue(auth.Metadata, key)`.
fn meta_string<'a>(credential: &'a Credential, key: &str) -> &'a str {
    credential.str(key).map(str::trim).unwrap_or_default()
}

/// Whether requests must wait for preparation: a missing project
/// (`ShouldPrepareRequestAuth`), or an access token Go's `ensureAccessToken` would
/// refresh before sending (empty, without an expiry, or inside five minutes of it).
pub(crate) fn must_prepare(credential: &Credential) -> bool {
    project_id(credential).is_empty() || !token_fresh(credential, Utc::now())
}

/// `ensureAccessToken`'s fast path: a token valid beyond the safety window.
fn token_fresh(credential: &Credential, now: DateTime<Utc>) -> bool {
    !meta_string(credential, "access_token").is_empty()
        && crate::kimi_http::expiration(credential).is_some_and(|e| e > now + TOKEN_SAFETY_WINDOW)
}

/// Whether the credential needs preparation at `now`: a missing project, a token Go's
/// `ensureAccessToken` would refresh, or a token inside the 30-minute refresh lead (the
/// background loop's `shouldRefresh`).
pub(crate) fn needs_prepare(credential: &Credential, now: DateTime<Utc>) -> bool {
    project_id(credential).is_empty()
        || !token_fresh(credential, now)
        || (!meta_string(credential, "refresh_token").is_empty()
            && crate::kimi_http::refresh_due(credential, Some(REFRESH_LEAD), now))
}

/// `refreshToken`'s metadata after a refresh grant at `now`.
pub(super) fn refresh_patch(tokens: &Tokens, now: DateTime<Utc>) -> MetadataPatch {
    let mut set = Map::new();
    set.insert("access_token".into(), Value::String(tokens.access_token.clone()));
    if !tokens.refresh_token.is_empty() {
        set.insert("refresh_token".into(), Value::String(tokens.refresh_token.clone()));
    }
    set.insert("expires_in".into(), Value::from(tokens.expires_in));
    set.insert("timestamp".into(), Value::from(now.timestamp_millis()));
    let expired = now.with_timezone(&chrono::Local) + chrono::TimeDelta::seconds(tokens.expires_in);
    set.insert(
        "expired".into(),
        Value::String(expired.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    );
    set.insert("type".into(), Value::String(PROVIDER.into()));
    MetadataPatch {
        set,
        remove: Vec::new(),
    }
}

/// `missingAntigravityProjectIDError`: 400 unless the cause carried a status.
fn missing_project(cause: Option<AuthError>) -> ExecError {
    let Some(cause) = cause else {
        return ExecError::local(400, FailureScope::Credential, "antigravity auth missing project_id");
    };
    let mut error = ExecError::local(
        cause.status.filter(|s| *s > 0).unwrap_or(400),
        FailureScope::Credential,
        format!("antigravity auth missing project_id: {}", cause.message),
    );
    error.retry_after = cause.retry_after;
    error
}

/// Credential preparation: `PrepareRequestAuth` for a credential without a project
/// (fresh access token, then the project lookup, whose failure blocks requests), else
/// the background `Refresh` (refresh grant; a project lookup failure only logs).
// ponytail: Go shares one refresh per refresh token across credentials (singleflight);
// the runtime's per-credential prepare lock covers the usual one-file-per-token case.
// Credits hints and refresh queues (antigravity_executor_credits.go) come with the
// executor.
pub(crate) async fn prepare(
    clients: &GoClients,
    credential: &Credential,
    cfg: &Config,
) -> Result<MetadataPatch, ExecError> {
    let oauth = OAuth::new(clients.get(&Proxy::effective(credential, cfg)));
    let now = Utc::now();
    let mut patch = MetadataPatch::default();
    let mut access = meta_string(credential, "access_token").to_owned();
    let fresh = token_fresh(credential, now);
    let missing = project_id(credential).is_empty();
    let lookup = |access: String| {
        let oauth = &oauth;
        async move {
            if access.trim().is_empty() {
                return Ok(String::new());
            }
            match tokio::time::timeout(ACQUISITION_TIMEOUT, oauth.project_id(&access)).await {
                Ok(result) => result,
                Err(_) => Err(AuthError::plain("context deadline exceeded")),
            }
        }
    };
    let refreshed = !missing || access.is_empty() || !fresh;
    if refreshed {
        let refresh = meta_string(credential, "refresh_token");
        if refresh.is_empty() {
            return Err(ExecError::local(401, FailureScope::Credential, "missing refresh token"));
        }
        let tokens = tokio::time::timeout(ACQUISITION_TIMEOUT, oauth.refresh(refresh))
            .await
            .map_err(|_| ExecError::local(500, FailureScope::Credential, "context deadline exceeded"))??;
        patch = refresh_patch(&tokens, now);
        access = tokens.access_token;
    }
    if !missing {
        return Ok(patch);
    }
    // A refresh already tried the lookup (ensureAntigravityProjectID, failure logged);
    // PrepareRequestAuth then looks again and reports its own outcome.
    let mut project = lookup(access.clone()).await;
    if refreshed {
        match &project {
            Ok(found) if !found.is_empty() => {}
            Ok(_) => project = lookup(access.clone()).await,
            Err(error) => {
                tracing::warn!("antigravity executor: ensure project id failed: {error}");
                project = lookup(access.clone()).await;
            }
        }
    }
    match project {
        Ok(project) if !project.is_empty() => {
            patch.set.insert("project_id".into(), Value::String(project));
            Ok(patch)
        }
        Ok(_) => Err(missing_project(None)),
        Err(cause) => Err(missing_project(Some(cause))),
    }
}
