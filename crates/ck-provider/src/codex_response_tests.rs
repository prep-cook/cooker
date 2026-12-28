use super::*;
use crate::rawjson;

#[test]
fn codex_retry_after_status_error_raw() {
    let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(90));
    let quota = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":60}}"#;
    let turn = r#"{"error":{"code":"turn_rate_limit_exceeded"}}"#;
    let cases = [
        (
            "seconds",
            429,
            "slow down",
            Some("90"),
            FailureScope::Model,
            Some(90..=90),
        ),
        (
            "date",
            429,
            "slow down",
            Some(date.as_str()),
            FailureScope::Model,
            Some(85..=90),
        ),
        (
            "body reset",
            429,
            quota,
            Some("90"),
            FailureScope::Credential,
            Some(60..=60),
        ),
        ("absent", 429, "slow down", None, FailureScope::Model, None),
        ("malformed", 429, "slow down", Some("later"), FailureScope::Model, None),
        ("turn limit", 429, turn, Some("90"), FailureScope::Model, Some(90..=90)),
        (
            "unavailable",
            503,
            "try again",
            Some("90"),
            FailureScope::Credential,
            None,
        ),
    ];
    for (name, status, body, header, scope, expected) in cases {
        let mut headers = HeaderMap::new();
        if let Some(value) = header {
            headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());
        }
        let got = status_error_raw(status, body, headers.clone(), false);
        assert_eq!((got.status, got.scope), (status, scope), "{name}");
        assert_eq!(got.body, body, "{name}");
        assert_eq!(*got.headers, headers, "{name}");
        match expected {
            Some(range) => assert!(
                got.retry_after.is_some_and(|wait| range.contains(&wait.as_secs())),
                "{name}: {:?}",
                got.retry_after
            ),
            None => assert_eq!(got.retry_after, None, "{name}"),
        }
    }
}

#[test]
fn a_turn_rate_limit_reads_the_retry_after_of_the_http_answer() {
    let mut headers = HeaderMap::new();
    headers.insert(http::header::RETRY_AFTER, "90".parse().unwrap());
    let body = br#"{"error":{"code":"turn_rate_limit_exceeded","message":"slow down"}}"#;
    for status in [429, 503] {
        let got = status_error(status, body, headers.clone(), false);
        assert_eq!((got.status, got.scope), (429, FailureScope::Model), "{status}");
        let wait = got.retry_after.expect("retry hint");
        assert!((89..=90).contains(&wait.as_secs()), "{wait:?}");
    }
}

#[test]
fn a_turn_rate_limit_under_body_error_keeps_its_retry_after() {
    let mut headers = HeaderMap::new();
    headers.insert(http::header::RETRY_AFTER, "90".parse().unwrap());
    let body = br#"{"body":{"error":{"code":"turn_rate_limit_exceeded"}}}"#;
    let got = status_error(429, body, headers, false);
    assert_eq!((got.status, got.scope), (429, FailureScope::Model));
    let wait = got.retry_after.expect("retry hint");
    assert!((89..=90).contains(&wait.as_secs()), "{wait:?}");
}

#[test]
fn a_turn_rate_limit_with_nothing_left_to_wait_still_states_a_hint() {
    let body = br#"{"error":{"code":"turn_rate_limit_exceeded"}}"#;
    for value in ["0", "Thu, 01 Jan 1970 00:00:01 GMT"] {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());
        let got = status_error(429, body, headers, false);
        assert_eq!(got.retry_after, Some(Duration::ZERO), "{value}");
    }
}

#[test]
fn codex_retry_after_in_stream_events() {
    for payload in [
        r#"{"type":"error","body":{"headers":{"retry-after":"30"},"error":{"code":"turn_rate_limit_exceeded"}}}"#,
        r#"{"type":"error","body":{"headers":{"retry-after":"30"},"error":{"code":"rate_limit_exceeded"}}}"#,
    ] {
        let (got, _) = terminal_failure("error", payload, false).expect("a failure");
        assert_eq!((got.status, got.scope), (429, FailureScope::Model), "{payload}");
        assert_eq!(got.retry_after, Some(Duration::from_secs(30)), "{payload}");
    }
}

#[test]
fn an_events_error_headers_stay_out_of_the_body() {
    for event in [
        r#"{"type":"error","error":{"code":"x","message":"m","headers":{"Authorization":"Bearer fixture"}}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"x","message":"m","headers":{"Authorization":"Bearer fixture"}}}}"#,
    ] {
        let kind = rawjson::get(event, "type");
        let (error, _) = terminal_failure(kind.str(), event, false).expect("a failure");
        let body = String::from_utf8_lossy(&error.body);
        assert_eq!(body, r#"{"error":{"code":"x","message":"m"}}"#, "{event}");
    }
}

/// The capacity words of a client, repeated in a refusal, leave the model alone.
#[test]
fn only_the_code_or_the_whole_message_means_the_model_is_at_capacity() {
    const FULL: &str = "Selected model is at capacity. Please try a different model.";
    let status = |body: &str| {
        let got = status_error(400, body.as_bytes(), HeaderMap::new(), false);
        (got.status, got.scope)
    };
    for body in [
        format!(r#"{{"error":{{"message":"{FULL}"}}}}"#),
        r#"{"error":{"code":"model_at_capacity","message":"x"}}"#.to_owned(),
        r#"{"error":{"type":"invalid_request_error","code":"model_at_capacity","message":"x"}}"#.to_owned(),
    ] {
        assert_eq!(status(&body), (429, FailureScope::Model), "{body}");
    }
    for body in [
        format!(r#"{{"error":{{"type":"invalid_request_error","message":"Unknown parameter: '{FULL}'"}}}}"#),
        format!(r#"{{"error":{{"type":"invalid_request_error","message":"{FULL}"}}}}"#),
        r#"{"error":{"message":"Invalid value: 'model_at_capacity'"}}"#.to_owned(),
        format!(r#"{{"error":{{"message":"bad input","param":"{FULL}"}}}}"#),
    ] {
        assert_eq!(status(&body).0, 400, "{body}");
        let event = format!(r#"{{"type":"response.failed","response":{body}}}"#);
        let (error, _) = terminal_failure("response.failed", &event, false).expect("a failure");
        assert_ne!(error.status, 429, "{event}");
    }
}
