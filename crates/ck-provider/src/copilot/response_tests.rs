use std::time::Duration;

use super::*;

/// The items of a checked body sent in `chunks`.
async fn read(chunks: &[&str], events: bool) -> Vec<Result<String, (u16, Option<Duration>)>> {
    let mut headers = HeaderMap::new();
    headers.insert(http::header::RETRY_AFTER, "7".parse().unwrap());
    let chunks: Vec<_> = chunks.iter().map(|c| Ok(Bytes::from(c.to_string()))).collect();
    checked(futures_util::stream::iter(chunks).boxed(), headers, events)
        .map(|item| match item {
            Ok(chunk) => Ok(String::from_utf8(chunk.to_vec()).unwrap()),
            Err(error) => Err((error.status, error.retry_after)),
        })
        .collect()
        .await
}

const LIMITED: (u16, Option<Duration>) = (429, Some(Duration::from_secs(7)));
const FAILED: (u16, Option<Duration>) = (502, None);
const TEXT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n";
const STOP: &str = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";

#[tokio::test]
async fn an_error_in_a_document_has_its_status() {
    for (body, failure) in [
        (r#"{"error":{"code":"rate_limit_exceeded"}}"#, LIMITED),
        (r#"{"error":{"type":"rate_limit_error"}}"#, LIMITED),
        (r#"{"type":"error","code":"rate_limit_exceeded"}"#, LIMITED),
        (r#"{"error":{"code":"server_error","message":"planted"}}"#, FAILED),
    ] {
        assert_eq!(read(&[body], false).await, [Err(failure)], "{body}");
        let (head, tail) = body.split_at(5);
        assert_eq!(read(&[head, tail], false).await, [Err(failure)], "{body}");
    }
    let answer = r#"{"error":null,"choices":[]}"#;
    assert_eq!(read(&[answer], false).await, [Ok(answer.to_owned())]);
    // Its length hides no error.
    let long = format!(
        "{{\"choices\":\"{}\",\"error\":{{\"code\":\"rate_limit_exceeded\"}}}}",
        "x".repeat(1 << 20)
    );
    let (head, tail) = long.split_at(100_000);
    assert_eq!(read(&[head, tail], false).await, [Err(LIMITED)]);
}

#[tokio::test]
async fn an_error_event_ends_the_stream_after_what_came_before_it() {
    let error = "data: {\"error\":{\"code\":\"rate_limit_exceeded\"}}\n\n";
    let both = format!("{TEXT}{error}{TEXT}");
    assert_eq!(read(&[&both], true).await, [Ok(TEXT.to_owned()), Err(LIMITED)]);
    let (head, tail) = error.split_at(10);
    assert_eq!(read(&[head, tail], true).await, [Err(LIMITED)]);
    // The event is read as the decoder reads it: its data lines joined, under its name.
    let split = "data: {\"error\":\ndata: {\"code\":\"rate_limit_exceeded\"}}\n\n";
    assert_eq!(read(&[split], true).await, [Err(LIMITED)]);
    let nested = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\"}}}\n\n";
    assert_eq!(read(&[nested], true).await, [Err(LIMITED)]);
    let named = "event: error\r\ndata: {\"message\":\"planted\"}\r\n\r\n";
    assert_eq!(read(&[named], true).await, [Err(FAILED)]);
    let unterminated = "data: {\"error\":{\"code\":\"x\"}}";
    assert_eq!(read(&[unterminated], true).await, [Err(FAILED)]);
    let none = "data: {\"error\":null,\"choices\":[]}\n\n";
    assert_eq!(read(&[none], true).await, [Ok(none.to_owned())]);
}

#[tokio::test]
async fn only_a_finish_reason_completes_a_stream_without_done() {
    let done = Ok("\n\ndata: [DONE]\n\n".to_owned());
    assert_eq!(read(&[STOP], true).await, [Ok(STOP.to_owned()), done.clone()]);
    let unterminated = STOP.trim_end();
    assert_eq!(read(&[unterminated], true).await, [Ok(unterminated.to_owned()), done]);
    let ended = format!("{STOP}data: [DONE]\n\n");
    let marker = Ok("data: [DONE]\n\n".to_owned());
    assert_eq!(read(&[&ended], true).await, [Ok(STOP.to_owned()), marker]);
    assert_eq!(read(&[TEXT], true).await, [Ok(TEXT.to_owned())]);
}
