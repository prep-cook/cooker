use std::net::SocketAddr;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::stream_upstream::{Captured, Reply, StreamUpstream};
use super::{publish, serving};

const PATH: &str = "/v1/audio/transcriptions";
const FORM: &str = "multipart/form-data; boundary=upload";
const KEY: &str = "fixture-client";
const ACCESS: &str = "access: {api-keys: [fixture-client]}\n";
const REPLY: &str =
    r#"{"text":"Birds fly.","language":"en","duration":2.928,"words":[{"text":"Birds","start":0.1,"end":0.18}]}"#;
const FILE: &[u8] = b"\0\xFA\r\naudio\xFF";

fn fields(fields: &[(&str, &str)], file: Option<&[u8]>) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(file) = file {
        body.extend_from_slice(b"--upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"some/dir/utterance.wav\"\r\nContent-Type: audio/wav\r\n\r\n");
        body.extend_from_slice(file);
        body.extend_from_slice(b"\r\n");
    }
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--upload\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(b"--upload--\r\n");
    body
}

fn config(accounts: &[(&str, &StreamUpstream)], access: &str) -> String {
    let mut config = format!("{access}api-keys:\n  xai:\n");
    for (name, upstream) in accounts {
        config.push_str(&format!(
            "    - {{name: {name}, base-url: '{}/v1', keys: [{{api-key: fixture-{name}}}]}}\n",
            upstream.url()
        ));
    }
    config
}

async fn send(addr: SocketAddr, key: &str, body: Vec<u8>) -> wreq::Response {
    wreq::Client::new()
        .post(format!("http://{addr}{PATH}"))
        .bearer_auth(key)
        .header("content-type", FORM)
        .body(body)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .unwrap()
}

async fn expect_transcript(response: wreq::Response) {
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Birds fly."), "{body}");
}

/// The fields beside the file when the client names English. xAI refuses `format` without a language.
const ENGLISH: &[(&str, &[u8])] = &[("language", b"en"), ("format", b"true")];

fn check_upload(captured: &Captured, file: &[u8], hint: &[(&str, &[u8])]) {
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.path, "/v1/stt");
    let content_type = captured.header("content-type").unwrap();
    let boundary = crate::inference::images::multipart_boundary(content_type).unwrap();
    let parts = ck_provider::multipart::parts(&captured.body, &boundary).unwrap();
    let (audio, fields) = parts.split_last().unwrap();
    let fields: Vec<_> = fields.iter().map(|f| (f.name.as_str(), f.body.as_slice())).collect();
    assert_eq!(fields, hint);
    assert_eq!(audio.name, "file");
    assert_eq!(audio.filename, "utterance.wav");
    assert_eq!(audio.header("Content-Type"), Some(b"audio/wav".as_slice()));
    assert_eq!(audio.body, file);
}

fn request(model: &str) -> Vec<u8> {
    fields(&[("model", model), ("language", "en")], Some(FILE))
}

#[tokio::test]
async fn transcription_formats_aliases_and_file_order() {
    let upstream = StreamUpstream::start([
        Reply::json(REPLY),
        Reply::json(REPLY),
        Reply::json(REPLY),
        Reply::json(REPLY),
        Reply::json(r#"{"text":"","duration":0,"language":"en"}"#),
    ])
    .await;
    let (rt, addr, server) = serving(&config(&[("speech", &upstream)], ACCESS)).await;
    let json_body = json!({"text": "Birds fly.", "usage": {"type": "duration", "seconds": 3}});
    let verbose = json!({"task": "transcribe", "language": "en", "duration": 2.928, "text": "Birds fly.",
        "words": [{"word": "Birds", "start": 0.1, "end": 0.18}], "segments": []});
    let mut segments_only = verbose.clone();
    segments_only["words"] = json!([]);
    // Use several chunks to exercise replay of binary data across record boundaries.
    let binary = FILE.repeat(5000);
    for (model, format, granularities, expected) in [
        ("grok-stt", "", &[][..], json_body),
        ("whisper-1", "text", &[][..], json!("Birds fly.")),
        ("gpt-4o-transcribe", "verbose_json", &["segment", "word"][..], verbose),
        (
            "gpt-4o-mini-transcribe",
            "verbose_json",
            &["segment"][..],
            segments_only,
        ),
        ("grok-stt", "text", &[][..], json!("")),
    ] {
        let mut args = vec![
            ("model", model),
            ("prompt", "ignored"),
            ("temperature", "0"),
            ("stream", "false"),
        ];
        if !format.is_empty() {
            args.push(("language", "en"));
        }
        if !format.is_empty() {
            args.push(("response_format", format));
        }
        args.extend(granularities.iter().map(|g| ("timestamp_granularities[]", *g)));
        let response = send(addr, KEY, fields(&args, Some(&binary))).await;
        let status = response.status();
        let returned_mime = response.headers()["content-type"].clone();
        let body = response.text().await.unwrap();
        assert_eq!(status, 200, "{body}");
        let mime = if format == "text" {
            "text/plain; charset=utf-8"
        } else {
            "application/json"
        };
        assert_eq!(returned_mime, mime);
        let body = if format == "text" {
            json!(body)
        } else {
            serde_json::from_str::<Value>(&body).unwrap()
        };
        assert_eq!(body, expected);
    }
    let captured = upstream.captured();
    assert_eq!(captured.len(), 5);
    for (index, item) in captured.iter().enumerate() {
        check_upload(item, &binary, if index == 0 { &[] } else { ENGLISH });
        assert_eq!(item.header("authorization"), Some("Bearer fixture-speech"));
    }
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn transcription_refusals_and_model_listing() {
    let upstream = StreamUpstream::start([]).await;
    let (rt, addr, server) = serving(&config(&[("speech", &upstream)], ACCESS)).await;
    for (args, file, reason) in [
        (vec![("model", "grok-stt")], None, "file is required"),
        (vec![], Some(FILE), "model is required"),
        (vec![("model", "other")], Some(FILE), "Model other is not supported"),
        (
            vec![("model", "grok-stt"), ("response_format", "srt")],
            Some(FILE),
            "response_format must be",
        ),
        (
            vec![("model", "grok-stt"), ("response_format", "vtt")],
            Some(FILE),
            "response_format must be",
        ),
        (
            vec![("model", "grok-stt"), ("stream", "true")],
            Some(FILE),
            "Streaming is not supported for transcriptions.",
        ),
    ] {
        let response = send(addr, KEY, fields(&args, file)).await;
        assert_eq!(response.status(), 400);
        assert!(response.text().await.unwrap().contains(reason), "{reason}");
    }
    let client = wreq::Client::new();
    let listing = client
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(listing.status(), 200);
    let listing: Value = serde_json::from_str(&listing.text().await.unwrap()).unwrap();
    for model in ["grok-tts", "grok-stt"] {
        assert!(
            listing["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == model)
        );
    }
    let wrong_route = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .bearer_auth(KEY)
        .header("content-type", "application/json")
        .body(r#"{"model":"grok-stt","messages":[{"role":"user","content":"hello"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_route.status(), 400);
    assert!(wrong_route.text().await.unwrap().contains(PATH));
    assert_eq!(upstream.requests(), 0);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn transcription_rejects_uploads_over_the_image_edit_body_limit() {
    let upstream = StreamUpstream::start([]).await;
    let rt = crate::testing::runtime(&config(&[("speech", &upstream)], ACCESS)).await;
    let block = Bytes::from(vec![0; 1 << 20]);
    // A complete form followed by a large epilogue still has to fit the boundary limit.
    let prefix = futures_util::stream::once(async { Ok::<_, std::io::Error>(Bytes::from(request("grok-stt"))) });
    let blocks = futures_util::stream::iter((0..(crate::MAX_REQUEST_BYTES >> 20)).map(move |_| Ok(block.clone())));
    let req = Request::post(PATH)
        .header("authorization", format!("Bearer {KEY}"))
        .header("content-type", FORM)
        .body(Body::from_stream(futures_util::StreamExt::chain(prefix, blocks)))
        .unwrap();
    let response = crate::routes::router(rt.clone()).oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(upstream.requests(), 0);
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn transcription_upstream_error_and_failover() {
    let orders = "routing: {providers: {order: [first, second]}}\n";
    for (failure, cooled) in [
        (Reply::status(429, "application/json", "{}"), true),
        (Reply::json(r#"{"text":"Incomplete"}"#), false),
    ] {
        let bad_audio = || Reply::status(400, "application/json", r#"{"error":"Bad audio"}"#);
        let first = StreamUpstream::start([failure, bad_audio()]).await;
        let second = StreamUpstream::start([Reply::json(REPLY), bad_audio()]).await;
        let accounts = config(&[("first", &first), ("second", &second)], ACCESS);
        let (rt, addr, server) = serving(&format!("{accounts}{orders}")).await;
        let binary = FILE.repeat(5000);
        let body = fields(&[("model", "grok-stt"), ("language", "en")], Some(&binary));
        expect_transcript(send(addr, KEY, body).await).await;
        check_upload(&first.captured()[0], &binary, ENGLISH);
        check_upload(&second.captured()[0], &binary, ENGLISH);
        let error = send(addr, KEY, request("grok-stt")).await;
        assert_eq!(error.status(), 400);
        assert!(error.text().await.unwrap().contains("Bad audio"));
        assert_eq!(
            (first.requests(), second.requests()),
            if cooled { (1, 2) } else { (2, 1) }
        );
        server.abort();
        rt.finish_shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn transcription_a_limited_key_needs_a_price_but_duration_is_not_a_debit() {
    let upstream = StreamUpstream::start([Reply::json(REPLY)]).await;
    let access = "access: {api-keys: [{key: fixture-client, models: [whisper-1], limit: {usd: 1, reset: never}}]}\n";
    let config = config(&[("speech", &upstream)], access);
    let (rt, addr, server) = serving(&config).await;
    let unpriced = send(addr, KEY, request("whisper-1")).await;
    assert_eq!(unpriced.status(), 403);
    assert!(
        unpriced
            .text()
            .await
            .unwrap()
            .contains(crate::observability::model_prices::NO_PRICE)
    );
    publish(
        &rt,
        &format!("{config}model-prices: [{{match: grok-stt, input: 1, output: 1}}]\n"),
    );
    let wrong_model = send(addr, KEY, request("grok-stt")).await;
    assert_eq!(wrong_model.status(), 403);
    assert!(
        wrong_model
            .text()
            .await
            .unwrap()
            .contains("API key may not use model grok-stt")
    );
    assert_eq!(upstream.requests(), 0);
    let allowed = send(addr, KEY, request("whisper-1")).await;
    expect_transcript(allowed).await;
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 0);
    assert_eq!(upstream.requests(), 1);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn transcription_refreshes_the_same_account_after_401() {
    let speech = StreamUpstream::start([Reply::status(401, "application/json", "{}"), Reply::json(REPLY)]).await;
    let tokens = StreamUpstream::start([Reply::json(
        r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
    )])
    .await;
    let (rt, addr, server) = serving(ACCESS).await;
    let db = rt.store.credential_backend();
    let credential = json!({
        "type": "xai", "access_token": "old-access", "refresh_token": "old-refresh",
        "base_url": format!("{}/v1", speech.url()), "token_endpoint": format!("{}/token", tokens.url()),
    });
    db.save(&db.auth_dir().join("xai.json"), credential.to_string().as_bytes())
        .unwrap();
    let next = db.scan(&rt.config()).unwrap();
    rt.store.reconcile_scanned(next.credentials, &next.read);
    let response = send(addr, KEY, request("grok-stt")).await;
    expect_transcript(response).await;
    assert_eq!(tokens.requests(), 1);
    let captured = speech.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].header("authorization"), Some("Bearer old-access"));
    assert_eq!(captured[1].header("authorization"), Some("Bearer new-access"));
    for item in &captured {
        check_upload(item, FILE, ENGLISH);
    }
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn transcription_drains_a_departed_limited_client_and_records_the_attempt() {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt as _;

    let release = Arc::new(tokio::sync::Notify::new());
    let upstream = StreamUpstream::start([Reply::json(REPLY).pause_reply(release.clone())]).await;
    let access = "access: {api-keys: [{key: fixture-client, limit: {usd: 1, reset: never}}]}\n";
    let settings = format!(
        "{}model-prices: [{{match: grok-stt, input: 1, output: 1}}]\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\n",
        config(&[("speech", &upstream)], access)
    );
    let (rt, addr, server) = serving(&settings).await;
    rt.usage_queue().configure(true, &rt.config());
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = request("whisper-1");
    let head = format!(
        "POST {PATH} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {KEY}\r\nContent-Type: {FORM}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    client.write_all(head.as_bytes()).await.unwrap();
    client.write_all(&body).await.unwrap();
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, upstream.received(0)).await.unwrap();
    tokio::time::pause();
    drop(client);
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::resume();
    release.notify_one();
    assert!(
        tokio::time::timeout(wait, upstream.delivered(0))
            .await
            .unwrap()
            .complete
    );
    tokio::time::timeout(wait, async {
        while !rt.tasks.is_empty() || rt.control.request_ids().live() != 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let records = rt.usage_queue().pop_oldest(10);
    assert_eq!(records.len(), 1);
    let record: Value = serde_json::from_slice(&records[0]).unwrap();
    assert_eq!(record["model"], "grok-stt");
    assert_eq!(record["public_route"], "grok-stt");
    assert_eq!(record["endpoint"], format!("POST {PATH}"));
    assert_eq!(record["tokens"]["total_tokens"].as_u64().unwrap_or(0), 0);
    assert_eq!(record["fail"]["status_code"], 499);
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 0);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}
