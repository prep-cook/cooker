//! Retry delays for inference requests.
use super::*;
use std::time::SystemTime;

/// HTTP delay-seconds or an HTTP date. Callers decide how to handle a past date.
pub(crate) fn http_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<SystemTime> {
    let raw = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        now.checked_add(Duration::from_secs(raw.parse().ok()?))
    } else {
        httpdate::parse_http_date(raw).ok()
    }
}

pub(crate) fn rate_limit_delay(status: u16, headers: &HeaderMap) -> Option<Duration> {
    if status != 429 {
        return None;
    }
    let now = SystemTime::now();
    http_retry_after(headers, now)?.duration_since(now).ok()
}

/// A shorter HTTP delay must not cut a provider cooldown short.
pub(crate) fn attach_headers(error: &mut ExecError, headers: HeaderMap) {
    error.retry_after = error
        .retry_after
        .max(rate_limit_delay(crate::classify::go_status(error), &headers));
    *error.headers = headers;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xai_free_usage_keeps_the_longer_cooldown() {
        for (header, seconds) in [("60", 86_400), ("90000", 90_000)] {
            let mut error = crate::xai_response::status_error(429, br#"{"code":"free-usage-exhausted"}"#);
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", header.parse().unwrap());
            attach_headers(&mut error, headers);
            assert_eq!(error.retry_after, Some(Duration::from_secs(seconds)));
        }
    }

    #[test]
    fn meta_subscription_reset_outlasts_a_shorter_header() {
        let body = br#"{"error":{"message":"subscription quota exhausted","resets_at":4102444800}}"#;
        let mut error = crate::meta::upstream_error(429, body);
        let reset = error.retry_after.unwrap();
        assert!(reset > Duration::from_secs(57));
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "57".parse().unwrap());
        attach_headers(&mut error, headers);
        assert_eq!(error.retry_after, Some(reset));
        assert_eq!(error.scope, FailureScope::Credential);
    }

    #[test]
    fn standard_retry_after_handles_dates_and_zero_without_accepting_extensions() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(10);
        for (raw, seconds) in [
            ("0", Some(10)),
            ("7", Some(17)),
            ("Thu, 01 Jan 1970 00:00:04 GMT", Some(4)),
            ("1.5", None),
            ("+2", None),
            ("9223372036854775807", None),
            ("1970-01-01T00:00:57Z", None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", raw.parse().unwrap());
            assert_eq!(
                http_retry_after(&headers, now),
                seconds.map(|n| std::time::UNIX_EPOCH + Duration::from_secs(n))
            );
        }
    }
}
