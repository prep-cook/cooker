//! What an error says about the account, the model's turns or the request itself.
use super::*;
use crate::rawjson;
use std::borrow::Cow;

/// An error body without the headers nested in its error object: they are not the client's
/// or a log's.
pub(crate) fn without_error_headers(body: &[u8]) -> Cow<'_, [u8]> {
    let text = String::from_utf8_lossy(body);
    let paths = [
        "error.headers",
        "headers",
        "body.error.headers",
        "response.error.headers",
    ];
    if !paths.iter().any(|p| rawjson::get(&text, p).exists()) {
        return Cow::Borrowed(body);
    }
    let clean = paths.iter().fold(text.into_owned(), |out, path| delete(&out, path));
    Cow::Owned(clean.into_bytes())
}

pub(super) fn has(body: &str, paths: &[&str], values: &[&str]) -> bool {
    paths
        .iter()
        .any(|p| values.contains(&lower(&rawjson::get(body, p)).as_str()))
}

/// The account is out of quota, whatever the model.
pub(super) fn is_account_quota(body: &str) -> bool {
    let codes = [
        "subscription_sharing_usage_limit_exceeded",
        "insufficient_quota",
        "credit_balance_exhausted",
    ];
    has(body, &["error.code", "code", "body.error.code"], &codes)
        || has(
            body,
            &["error.type", "type", "body.error.type"],
            &["insufficient_quota"],
        )
}

/// A passing limit on the model's turns.
pub(super) fn is_turn_rate_limit(body: &str) -> bool {
    has(
        body,
        &["error.code", "code", "body.error.code"],
        &["turn_rate_limit_exceeded"],
    )
}

/// OpenAI's 400, without a code, for a model the account's plan lacks and another account may
/// have. The model's name is the only free part of the sentence.
pub(crate) fn plan_lacks_model(message: &str) -> bool {
    message
        .trim()
        .to_ascii_lowercase()
        .strip_prefix("the '")
        .and_then(|rest| rest.strip_suffix("' model is not supported when using codex with a chatgpt account."))
        .is_some_and(|model| !model.is_empty() && !model.contains('\''))
}

/// An account quota, a usage limit or a turn limit.
pub(crate) fn is_limit(body: &str) -> bool {
    is_account_quota(body) || is_usage_limit(body) || is_turn_rate_limit(body)
}

/// An error that names a policy: the request's fault whatever the status, but for 402 and 429.
pub(super) fn is_policy_refusal(status: u16, body: &str) -> bool {
    let paths = ["error.code", "code", "response.error.code", "body.error.code"];
    !matches!(status, 402 | 429) && has(body, &paths, &POLICY_CODES)
}

/// The wait a `Retry-After` states. Zero and a past date state one too.
pub(super) fn after(raw: &str) -> Option<Duration> {
    if raw.trim() == "0" {
        return Some(Duration::ZERO);
    }
    let now = SystemTime::now();
    let until = crate::quota::retry_after(raw, now)?;
    Some(until.duration_since(now).unwrap_or_default())
}

/// Gives a turn rate limit the `Retry-After` its error event carries, outermost first.
pub(crate) fn event_retry_after(error: &mut ExecError, event: &str) {
    if error.retry_after.is_some() || !is_turn_rate_limit(&String::from_utf8_lossy(&error.body)) {
        return;
    }
    error.retry_after = [
        "headers",
        "body.headers",
        "error.headers",
        "body.error.headers",
        "response.error.headers",
    ]
    .iter()
    .find_map(|path| {
        let mut found = None;
        rawjson::get(event, path).each(|name, value| {
            if name.str().eq_ignore_ascii_case("retry-after") {
                found = after(if value.kind() == Kind::String {
                    value.str()
                } else {
                    value.json()
                });
            }
            found.is_none()
        });
        found
    });
}

/// The upstream's policy refusals: the request is refused, whichever account sends it.
pub(super) const POLICY_CODES: [&str; 6] = [
    "cyber_policy",
    "cyber_policy_violation",
    "bio_policy",
    "misalignment_policy_violation",
    "content_policy_violation",
    "image_content_policy_violation",
];
