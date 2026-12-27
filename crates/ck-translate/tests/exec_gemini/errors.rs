//! What a failing upstream tells the attempt, and the tool setting a mixed request needs.

use super::*;
use std::time::Duration;

const ASK: &str = r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
const PARTIAL: &str =
    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hel\"}]}}]}\r\n\r\n";

#[tokio::test]
async fn an_error_in_the_stream_keeps_its_status_and_code() {
    for (before, error, status, code) in [
        (
            "",
            r#"{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}"#,
            429,
            "RESOURCE_EXHAUSTED",
        ),
        (
            PARTIAL,
            r#"{"code":503,"message":"busy","status":"UNAVAILABLE"}"#,
            503,
            "UNAVAILABLE",
        ),
        ("", r#"{"status":"RESOURCE_EXHAUSTED"}"#, 429, "RESOURCE_EXHAUSTED"),
        ("", r#"{"message":"odd"}"#, 502, "api_error"),
    ] {
        let streams = Streams::new();
        let sse = format!("{before}data: {{\"error\":{error}}}\r\n\r\n");
        let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
        let run = run(&streams, &upstream, Client::Gemini, Operation::Generate, ASK, 64).await;
        let (outcome, published, _) = produce(&streams, run.started.unwrap()).await;
        let failed = outcome.unwrap_err();
        assert_eq!((failed.status, failed.scope), (status, scope_of(status)), "{error}");
        assert_eq!(published.terminal, Some(Terminal::UpstreamError));
        let kinds = kinds(&published);
        assert_eq!(kinds.last().map(String::as_str), Some("x_ck.error"), "{kinds:?}");
        let record = String::from_utf8_lossy(published.records.last().unwrap()).into_owned();
        assert!(record.contains(&format!("\"code\":\"{code}\"")), "{record}");
        assert_eq!(kinds.len() > 1, !before.is_empty(), "{kinds:?}");
        assert_eq!(upstream.requests(), 1);
    }
}

fn scope_of(status: u16) -> FailureScope {
    match status {
        429 => FailureScope::Model,
        500.. => FailureScope::Credential,
        _ => FailureScope::Request,
    }
}

#[tokio::test]
async fn a_429_carries_the_upstream_retry_delay() {
    let info =
        r#"{"error":{"code":429,"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"34s"}]}}"#;
    for (body, header, expected) in [
        ("{}", Some("7"), Some(7)),
        (info, None, Some(34)),
        (info, Some("7"), Some(34)),
        ("{}", None, None),
    ] {
        let streams = Streams::new();
        let mut reply = Reply::status(429, "application/json", body);
        if let Some(header) = header {
            reply = reply.header("retry-after", header);
        }
        let upstream = StreamUpstream::start([reply]).await;
        let run = run(&streams, &upstream, Client::Gemini, Operation::Generate, ASK, 64).await;
        let error = run.started.err().unwrap();
        assert_eq!(error.scope, FailureScope::Model);
        assert_eq!(
            error.retry_after,
            expected.map(Duration::from_secs),
            "{body} {header:?}"
        );
    }
}

#[tokio::test]
async fn functions_beside_native_tools_ask_for_server_side_invocations() {
    let functions = r#"{"functionDeclarations":[{"name":"f"}]}"#;
    for (tools, config, expected) in [
        (format!(r#"{functions},{{"googleSearch":{{}}}}"#), "", Some(true)),
        (format!(r#"{functions},{{"url_context":{{}}}}"#), "", Some(true)),
        (
            format!(r#"{functions},{{"codeExecution":{{}}}}"#),
            r#","toolConfig":{"includeServerSideToolInvocations":false}"#,
            Some(false),
        ),
        (functions.to_owned(), "", None),
        (r#"{"googleSearch":{}}"#.to_owned(), "", None),
    ] {
        let streams = Streams::new();
        let upstream = StreamUpstream::start([Reply::sse(SSE)]).await;
        let body = format!(r#"{{"contents":[{{"role":"user","parts":[{{"text":"hi"}}]}}],"tools":[{tools}]{config}}}"#);
        let run = run(&streams, &upstream, Client::Gemini, Operation::Generate, &body, 64).await;
        produce(&streams, run.started.unwrap()).await.0.unwrap();
        let sent = json_body(&upstream.captured()[0]);
        let flag = &sent["toolConfig"]["includeServerSideToolInvocations"];
        assert_eq!(flag.as_bool(), expected, "{sent}");
    }
}
