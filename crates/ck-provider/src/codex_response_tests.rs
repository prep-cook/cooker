use super::*;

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
fn a_turn_rate_limit_event_under_body_error_keeps_its_hint() {
    let event =
        r#"{"type":"error","body":{"headers":{"retry-after":"30"},"error":{"code":"turn_rate_limit_exceeded"}}}"#;
    let (got, _) = terminal_failure("error", event, false).expect("a failure");
    assert_eq!((got.status, got.scope), (429, FailureScope::Model));
    let wait = got.retry_after.expect("retry hint");
    assert!((29..=30).contains(&wait.as_secs()), "{wait:?}");
}

#[test]
fn an_events_error_headers_stay_out_of_the_body() {
    for event in [
        r#"{"type":"error","error":{"code":"x","message":"m","headers":{"Authorization":"Bearer fixture"}}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"x","message":"m","headers":{"Authorization":"Bearer fixture"}}}}"#,
    ] {
        let kind = gjson::get(event, "type");
        let (error, _) = terminal_failure(kind.str(), event, false).expect("a failure");
        let body = String::from_utf8_lossy(&error.body);
        assert_eq!(body, r#"{"error":{"code":"x","message":"m"}}"#, "{event}");
    }
}
