//! SDP ICE credentials never reach the request log.

use super::*;

/// SDP ICE credentials never reach the request log, in any section, while the client and
/// the upstream still get them byte for byte.
#[tokio::test]
#[ignore = "OBS-1: request capture and SDP-redacting spool are not installed"]
async fn sdp_ice_credentials_stay_out_of_the_whole_log() {
    const ANSWER: &str = "v=0\r\na=ice-ufrag:answerufrag\r\na=ice-pwd:answer+pwd/secret\r\n";
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let received = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let upstream_url = serve(axum::Router::new().fallback({
        let received = received.clone();
        move |body: axum::body::Bytes| async move {
            *received.lock().unwrap() = body.to_vec();
            let mut response = (StatusCode::CREATED, ANSWER).into_response();
            let h = response.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
            h.insert(header::LOCATION, HeaderValue::from_static("/v1/live/call-123"));
            response
        }
    }))
    .await;
    let proxy = start(dir, &upstream_url).await;
    let body = r#"{"sdp":"v=0\r\na=ice-ufrag:offerufrag\r\na=ice-pwd:offer+pwd/secret\r\n","session":{"model":"gpt-live-1-codex"}}"#;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201);
    assert_eq!(
        response.text().await.unwrap(),
        ANSWER,
        "the client gets the answer unchanged"
    );
    let sent = String::from_utf8(received.lock().unwrap().clone()).unwrap();
    assert!(
        sent.contains(r"a=ice-ufrag:offerufrag\r\na=ice-pwd:offer+pwd/secret\r\n"),
        "the upstream gets the offer's credentials: {sent}"
    );

    let log = log_with(dir, "URL: /v1/live\n").await;
    for secret in ["offerufrag", "offer+pwd", "answerufrag", "answer+pwd", "pwd/secret"] {
        assert!(!log.contains(secret), "{secret} in {log}");
    }
    // Every SDP attribute line holds `name:value`, so it prints as the placeholder and its
    // `\r` goes with the rest of the line; the JSON-quoted offer is one word.
    for (name, line) in [
        ("REQUEST BODY", r#""sdp":"<redacted url>""#),
        ("API REQUEST 1", r#""sdp":"<redacted url>""#),
        ("API RESPONSE 1", "<redacted url>\n<redacted url>"),
        ("RESPONSE", "<redacted url>\n<redacted url>\n"),
    ] {
        let text = section(&log, name);
        assert!(text.contains(line), "{name}: {text}");
    }
}

/// Bodies past the in-memory limit go to the spool file; their ICE credentials are
/// redacted before they get there.
#[tokio::test]
#[ignore = "OBS-1: request capture and SDP-redacting spool are not installed"]
async fn sdp_ice_credentials_stay_out_of_spooled_sections() {
    let padding = "a=x-pad:0123456789abcdef0123456789abcdef0123456789abcdef\r\n".repeat(2048);
    let answer = format!("v=0\r\n{padding}a=ice-ufrag:answerufrag\r\na=ice-pwd:answerpwd\r\n");
    assert!(answer.len() > 100 << 10, "past the in-memory limit");
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let upstream_url = serve(axum::Router::new().fallback({
        let answer = answer.clone();
        // Reads the whole offer first, as a real server would before answering.
        move |_offer: axum::body::Bytes| async move {
            let mut response = (StatusCode::CREATED, answer).into_response();
            let h = response.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
            h.insert(header::LOCATION, HeaderValue::from_static("/v1/live/call-123"));
            response
        }
    }))
    .await;
    let proxy = start(dir, &upstream_url).await;
    let offer = format!("v=0\r\n{padding}a=ice-ufrag:offerufrag\r\na=ice-pwd:offerpwd\r\n");
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .header("content-type", "application/sdp")
        .body(offer)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    assert_eq!(status, 201, "{text}");
    assert_eq!(text, answer);
    let log = log_with(dir, "URL: /v1/live\n").await;
    for secret in ["offerufrag", "offerpwd", "answerufrag", "answerpwd"] {
        assert!(!log.contains(secret), "{secret} in the log");
    }
    // The relay sends its offer upstream as one JSON line; the upstream's answer stays SDP,
    // whose every attribute line, `name:value`, prints as the placeholder.
    let text = section(&log, "API RESPONSE 1");
    assert!(
        text.matches("<redacted url>\n").count() > 2048,
        "API RESPONSE 1 logged in full"
    );
}

/// A live response the request log streams to its spool (an event-stream content type)
/// is redacted too when the log is written.
#[tokio::test]
#[ignore = "OBS-1: request capture and SDP-redacting spool are not installed"]
async fn sdp_ice_credentials_stay_out_of_a_spooled_downstream_response() {
    const ANSWER: &str = "v=0\r\na=ice-ufrag:streamufrag\r\na=ice-pwd:streampwd\r\n";
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let upstream_url = serve(axum::Router::new().fallback(|_offer: axum::body::Bytes| async move {
        let mut response = (StatusCode::CREATED, ANSWER).into_response();
        let h = response.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        h.insert(header::LOCATION, HeaderValue::from_static("/v1/live/call-123"));
        response
    }))
    .await;
    let proxy = start(dir, &upstream_url).await;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .header("content-type", "application/sdp")
        .body("v=0\r\n")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201);
    assert_eq!(
        response.text().await.unwrap(),
        ANSWER,
        "the client gets the answer unchanged"
    );
    let log = log_with(dir, "URL: /v1/live\n").await;
    for secret in ["streamufrag", "streampwd"] {
        assert!(!log.contains(secret), "{secret} in {log}");
    }
    let downstream = section(&log, "RESPONSE");
    assert!(
        downstream.contains("v=0\r\n<redacted url>\n<redacted url>\n"),
        "{downstream}"
    );
}
