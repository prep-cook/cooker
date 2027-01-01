//! Gemini HTTP action coverage.
use super::*;

const HI: &str = r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
const FIRST: &str = r#"{"responseId":"r1","modelVersion":"gemini-2.5-flash","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"he"}]}}],"usageMetadata":{"promptTokenCount":3,"totalTokenCount":3}}"#;
const FINAL: &str = r#"{"responseId":"r1","modelVersion":"gemini-2.5-flash","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;
fn imagen_scenario(name: &str) -> serde_json::Value {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../ck-provider/tests/fixtures/vertex_go.json")).unwrap();
    fixture["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|scenario| scenario["name"] == name)
        .unwrap()
        .clone()
}

fn start(mock: &Mock, family: &str, model: &str) -> Service {
    start_with_keys(mock, family, model, "          - api-key: AIza-fake-upstream\n")
}

fn start_with_keys(mock: &Mock, family: &str, model: &str, keys: &str) -> Service {
    start_with_models(
        mock,
        family,
        keys,
        &format!("        - name: {model}\n          alias: public-model\n          force-mapping: true\n"),
    )
}

fn start_with_models(mock: &Mock, family: &str, keys: &str, models: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\naccess:\n  api-keys: [{CLIENT_KEY}]\napi-keys:\n  {family}:\n    - name: mock-google\n      base-url: {}\n      keys:\n{keys}      models:\n{models}",
            mock.base_url().trim_end_matches("/v1"),
        )
    })
    .managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    service
}

fn action(service: &Service, action: &str) -> Response {
    action_with(service, action, HI)
}

fn action_with(service: &Service, action: &str, body: &str) -> Response {
    action_with_headers(service, action, body, &[("x-goog-api-key", CLIENT_KEY)])
}

fn action_with_headers(service: &Service, action: &str, body: &str, headers: &[(&str, &str)]) -> Response {
    http::post_to(
        service.port,
        &format!("/v1beta/models/public-model:{action}"),
        None,
        headers,
        body,
    )
}

#[test]
fn a_bare_count_endpoint_refusal_cools_nothing() {
    let mock = Mock::start(vec![
        Reply::Json(501, String::new()),
        Reply::Json(405, String::new()),
        Reply::Json(200, r#"{"totalTokens":7}"#.into()),
    ]);
    let service = start(&mock, "gemini", "gemini-2.5-flash");
    assert_eq!(action(&service, "countTokens").status, 501);
    assert_eq!(action(&service, "countTokens").status, 405);
    let reply = action(&service, "countTokens");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(mock.seen().len(), 3);
}

#[test]
fn gemini_http_uses_the_path_model_and_preserves_client_framing() {
    let sse = Reply::Sse {
        events: vec![FIRST.into(), FINAL.into()],
        hold_before: None,
        truncate: false,
    };
    let mock = Mock::start(vec![sse.clone(), sse.clone(), sse]);
    let service = start(&mock, "gemini", "gemini-2.5-flash");
    let buffered = action(&service, "generateContent?$alt=json");
    assert_eq!(buffered.status, 200, "{}", buffered.body);
    assert_eq!(
        header(&buffered.head, "content-type").as_deref(),
        Some("application/json")
    );
    let buffered = buffered.json();
    assert_eq!(
        buffered["candidates"][0]["content"]["parts"],
        json!([{"text":"he"}, {"text":"ok"}])
    );
    assert_eq!(buffered["candidates"][0]["finishReason"], "STOP");
    assert_eq!(buffered["usageMetadata"]["totalTokenCount"], 5);
    assert_eq!(buffered["modelVersion"], "public-model");

    let streamed = action(&service, "streamGenerateContent?alt=sse");
    assert_eq!(streamed.status, 200, "{}", streamed.body);
    assert_eq!(
        header(&streamed.head, "content-type").as_deref(),
        Some("text/event-stream")
    );
    let frames: Vec<serde_json::Value> = streamed
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2, "{}", streamed.body);
    assert_eq!(frames[0]["candidates"][0]["content"]["parts"][0]["text"], "he");
    assert_eq!(frames[1]["candidates"][0]["content"]["parts"][0]["text"], "ok");
    assert_eq!(frames[1]["candidates"][0]["finishReason"], "STOP");
    assert_eq!(frames[1]["usageMetadata"]["totalTokenCount"], 5);
    assert!(frames.iter().all(|frame| frame["modelVersion"] == "public-model"));
    let array = action_with_headers(
        &service,
        "streamGenerateContent?$alt=json",
        HI,
        &[("x-goog-api-key", CLIENT_KEY), ("X-Ck-Stream-Cursor", "v1.b.0")],
    );
    assert_eq!(array.status, 200, "{}", array.body);
    assert_eq!(array.json(), json!(frames));
    let id = header(&array.head, super::stream_resume::STREAM).unwrap();
    assert_eq!(
        header(&array.head, super::stream_resume::CURSOR).as_deref(),
        Some("v1.b.0")
    );
    let suffix = super::stream_resume::get(
        &service,
        "?after=v1.b.1",
        None,
        &[(super::stream_resume::STREAM, &id), ("x-goog-api-key", CLIENT_KEY)],
    );
    assert_eq!(suffix.status, 200, "{}", suffix.body);
    assert_eq!(
        header(&suffix.head, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(suffix.body, array.body[1..]);
    let seen = mock.seen();
    assert_eq!(seen.len(), 3);
    for request in seen {
        assert_eq!(
            request.path,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        let body = upstream_body(&request);
        assert_eq!(body["contents"][0]["parts"][0]["text"], "hi");
        assert!(body.get("model").is_none());
    }
    service.wait_remaining(85);
}

#[test]
fn gemini_generate_without_alt_uses_forced_alias_wire() {
    let sse = Reply::Sse {
        events: vec![FINAL.into()],
        hold_before: None,
        truncate: false,
    };
    let mock = Mock::start(vec![Reply::Json(200, FINAL.into()), sse.clone(), sse]);
    let service = start(&mock, "gemini", "gemini-2.5-flash");
    let buffered = action_with(&service, "generateContent", &format!("{{\"stream\":true,{}", &HI[1..]));
    assert_eq!(buffered.status, 200, "{}", buffered.body);
    assert_eq!(buffered.json()["modelVersion"], "public-model");
    assert_eq!(
        header(&buffered.head, "content-type").as_deref(),
        Some("application/json")
    );

    let body = format!("{{\"stream\":false,\"model\":\"wrong-model\",{}", &HI[1..]);
    let streamed = action_with(&service, "streamGenerateContent", &body);
    assert_eq!(streamed.status, 200, "{}", streamed.body);
    assert_eq!(
        header(&streamed.head, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(streamed.json()[0]["modelVersion"], "public-model");

    // Native request ingress preserves body `stream` as an original, not a route-mode field.
    let explicit = action_with(&service, "streamGenerateContent?$alt=json", &body);
    assert_eq!(explicit.status, 200, "{}", explicit.body);
    assert_eq!(
        header(&explicit.head, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(explicit.json()[0]["modelVersion"], "public-model");

    let seen = mock.seen();
    assert_eq!(seen.len(), 3);
    for (request, action, model) in [
        (&seen[0], "generateContent", "gemini-2.5-flash"),
        (&seen[1], "streamGenerateContent?alt=sse", "gemini-2.5-flash"),
        (&seen[2], "streamGenerateContent?alt=sse", "models/gemini-2.5-flash"),
    ] {
        assert_eq!(request.path, format!("/v1beta/models/gemini-2.5-flash:{action}"));
        assert_eq!(upstream_body(request)["model"], model);
    }
}

#[test]
fn gemini_generate_query_keys_and_malformed_queries_keep_canonical_wire() {
    let actions = [
        "alt=",
        "alt=sse",
        "%24%61lt",
        "%61lt=%zz",
        "alt=sse;other=1",
        "other=%zz",
    ];
    let sse = Reply::Sse {
        events: vec![FIRST.into(), FINAL.into()],
        hold_before: None,
        truncate: false,
    };
    let mock = Mock::start(vec![sse; actions.len()]);
    let service = start(&mock, "gemini", "gemini-2.5-flash");
    for query in actions {
        let response = action(&service, &format!("generateContent?{query}"));
        assert_eq!(response.status, 200, "{query}: {}", response.body);
        assert_eq!(
            response.json()["candidates"][0]["content"]["parts"],
            json!([{"text":"he"}, {"text":"ok"}])
        );
    }
    let seen = mock.seen();
    assert_eq!(seen.len(), actions.len());
    for request in seen {
        assert_eq!(
            request.path,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert!(upstream_body(&request).get("model").is_none());
    }
}

#[test]
fn gemini_generate_without_a_selected_forced_alias_keeps_sse_folding() {
    for (model, models) in [
        (
            "public-model",
            "        - name: gemini-2.5-flash\n          alias: public-model\n",
        ),
        (
            "gemini-2.5-flash",
            "        - name: gemini-2.5-flash\n          force-mapping: true\n",
        ),
    ] {
        let mock = Mock::start(vec![Reply::Sse {
            events: vec![FIRST.into(), FINAL.into()],
            hold_before: None,
            truncate: false,
        }]);
        let service = start_with_models(&mock, "gemini", "          - api-key: AIza-fake-upstream\n", models);
        let response = http::post_to(
            service.port,
            &format!("/v1beta/models/{model}:generateContent"),
            None,
            &[("x-goog-api-key", CLIENT_KEY)],
            HI,
        );
        assert_eq!(response.status, 200, "{}", response.body);
        assert_eq!(
            response.json()["candidates"][0]["content"]["parts"],
            json!([{"text":"he"}, {"text":"ok"}])
        );
        let seen = mock.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].path,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert!(upstream_body(&seen[0]).get("model").is_none());
    }
}

#[test]
fn gemini_http_imagen_key_keeps_the_native_predictions() {
    let json = imagen_scenario("key_imagen_untranslated_response");
    let sse = imagen_scenario("key_imagen_stream");
    let upstream =
        |fixture: &serde_json::Value| Reply::Json(200, fixture["replies"][0]["body"].as_str().unwrap().into());
    let large = format!(
        r#"{{"predictions":[{{"bytesBase64Encoded":"{}"}}],"usageMetadata":{{"totalTokenCount":4}}}}"#,
        "AAAA".repeat(33_000)
    );
    let mock = Mock::start(vec![
        upstream(&json),
        upstream(&sse),
        upstream(&sse),
        Reply::Json(200, large.clone()),
    ]);
    let model = json["model"].as_str().unwrap();
    let service = start(&mock, "vertex", model);

    let buffered = action_with(&service, "generateContent", json["payload"].as_str().unwrap());
    assert_eq!(buffered.status, 200, "{}", buffered.body);
    assert_eq!(
        header(&buffered.head, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(buffered.body, json["output"].as_str().unwrap());

    let payload = sse["payload"].as_str().unwrap();
    let expected = sse["chunks"][0].as_str().unwrap();
    let streamed = action_with_headers(
        &service,
        "streamGenerateContent?alt=sse",
        payload,
        &[("x-goog-api-key", CLIENT_KEY), ("X-Ck-Stream-Cursor", "v1.e.0")],
    );
    assert_eq!(streamed.status, 200, "{}", streamed.body);
    assert_eq!(
        header(&streamed.head, "content-type").as_deref(),
        Some("text/event-stream")
    );
    assert_eq!(streamed.body, format!("data: {expected}\nid: v1.e.1\n\n"));

    let array = action_with(&service, "streamGenerateContent?alt=json", payload);
    assert_eq!(array.status, 200, "{}", array.body);
    assert_eq!(
        array.json(),
        json!([serde_json::from_str::<serde_json::Value>(expected).unwrap()])
    );
    assert_eq!(service.remaining(), 100);
    let large_reply = action_with(&service, "generateContent", payload);
    assert_eq!(large_reply.status, 200);
    assert_eq!(
        large_reply.body, large,
        "Imagen must survive multiple canonical records"
    );
    let seen = mock.seen();
    let path = format!("/v1/publishers/google/models/{model}:predict");
    assert_eq!(
        seen.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        [path.as_str(); 4]
    );
    service.wait_remaining(96);
    let lines = attempts(&service, 4);
    assert_eq!(
        lines.iter().map(|line| number(line, "charged")).collect::<Vec<_>>(),
        [0, 0, 0, 4]
    );
    assert!(
        lines[..3]
            .iter()
            .all(|line| field(line, "usage").as_deref() == Some("unreported"))
    );
}

#[test]
fn gemini_actions_keep_the_baseline_route_and_error_surface() {
    let mock = Mock::start(vec![]);
    let service = start(&mock, "gemini", "gemini-2.5-flash");
    let post = |path: &str, key: &str| http::post_to(service.port, path, None, &[("x-goog-api-key", key)], HI);
    let missing = post("/v1beta/models/public-model", CLIENT_KEY);
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json()["error"]["status"], "NOT_FOUND");
    let unknown = action(&service, "unknown");
    assert_eq!(unknown.status, 404, "{}", unknown.body);
    assert_eq!(unknown.json()["error"]["status"], "NOT_FOUND");
    let detail = post("/v1/models/public-model:generateContent", CLIENT_KEY);
    assert_eq!(detail.status, 405);
    assert_eq!(http::header(&detail.head, "allow").as_deref(), Some("GET,HEAD"));
    assert_eq!(
        post("/v1beta/models/public-model:generateContent", "wrong-key").status,
        401
    );
    let interactions = post("/v1beta/interactions", CLIENT_KEY);
    assert_eq!(interactions.status, 501);
    assert!(interactions.body.contains("The Interactions API is not supported"));
    assert!(mock.seen().is_empty());
}

#[test]
fn an_unknown_gemini_action_still_reports_an_over_limit_chunked_body() {
    use std::{io::Write as _, net::TcpStream};

    let mut service = Service::with_config(|port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\n  max-request-body-bytes: 32\naccess:\n  api-keys: [{CLIENT_KEY}]\n"
        )
    });
    service.start();
    let mut conn = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    write!(conn, "POST /v1beta/models/public-model:unknown HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Goog-Api-Key: {CLIENT_KEY}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n40\r\n{}\r\n0\r\n\r\n", service.port, "x".repeat(64)).unwrap();
    let (head, body) = http::read_message(&mut conn).expect("a response");
    let response = http::parse(head, body);
    assert_eq!(response.status, 413, "{}", response.body);
    assert_eq!(response.json()["error"]["message"], "http: request body too large");
}

#[test]
fn http_count_uses_the_upstream_and_never_charges_the_client_key() {
    let mock = Mock::start(vec![
        Reply::Json(500, r#"{"error":{"message":"mock failure"}}"#.into()),
        Reply::Json(200, r#"{"totalTokens":7}"#.into()),
        Reply::Json(200, r#"{"totalTokens":7}"#.into()),
    ]);
    let service = start_with_keys(
        &mock,
        "gemini",
        "gemini-2.5-flash",
        "          - api-key: AIza-fake-upstream\n          - api-key: AIza-fake-retry\n",
    );
    let reply = action(&service, "countTokens");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json(), json!({"totalTokens":7}));
    let reply = http::post_to(
        service.port,
        "/v1/messages/count_tokens",
        None,
        &[("x-api-key", CLIENT_KEY)],
        r#"{"model":"public-model","messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json(), json!({"input_tokens":7}));
    assert_eq!(
        mock.seen().iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        ["/v1beta/models/gemini-2.5-flash:countTokens"; 3]
    );
    assert_eq!(service.remaining(), 100);
}

#[test]
fn gemini_and_anthropic_count_refuse_before_consuming_the_body() {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!("server:\n  host: 127.0.0.1\n  port: {port}\naccess:\n  api-keys: [{CLIENT_KEY}, {OTHER_KEY}]\n",)
    })
    .managed();
    service.limit(CLIENT_KEY, 0);
    service.start();
    let message = "The API key has reached its token limit.";
    let refuse = |path: &str| {
        assert_eq!(http::post_incomplete_to(service.port, path, "wrong-key").status, 401);
        let reply = http::post_incomplete_to(service.port, path, CLIENT_KEY);
        assert_eq!(reply.status, 429, "{}", reply.body);
        reply
    };
    assert_eq!(
        refuse("/v1beta/models/public-model:generateContent").json(),
        json!({"error":{"code":429,"message":message,"status":"RESOURCE_EXHAUSTED"}})
    );
    let refused = refuse("/v1/messages/count_tokens");
    let id = header(&refused.head, "request-id").unwrap();
    assert_eq!(
        refused.json(),
        json!({"type":"error","error":{"type":"rate_limit_error","message":message},"request_id":id})
    );
    assert_eq!(service.remaining(), 0);
}

#[test]
fn anthropic_count_endpoint_unavailable_preserves_quota_and_has_an_observation() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../ck-provider/tests/device_fixtures/kimi/claude-count-tokens-upstream.json"
    ))
    .unwrap();
    let mock = Mock::start(vec![Reply::Json(
        404,
        r#"{"error":{"message":"Counting endpoint unavailable"}}"#.into(),
    )]);
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: dummy-management-fixture}}\nobservability: {{logs: {{request-log: true, error-logs-max-files: 0}}}}\naccess:\n  api-keys: [{CLIENT_KEY}]\n",
        )
    });
    service.limit(CLIENT_KEY, 100);
    let db_path = service.root.join("cooker.db");
    let (store, _) = cooker::load_config(&db_path, &service.config, cooker::FirstImport::Required).unwrap();
    let db = ck_server::store::credential_store::CredentialDb::initialize(store).unwrap();
    let credential = json!({
        "type": fixture["credential"]["type"],
        "access_token": "count-fixture-access", "refresh_token": "count-fixture-refresh",
        "device_id": "count-fixture-device", "base_url": format!("{}/coding", mock.base_url().trim_end_matches("/v1"))
    });
    db.save(
        &db.auth_dir().join("kimi-fixture.json"),
        &serde_json::to_vec(&credential).unwrap(),
    )
    .unwrap();
    drop(db);
    service.start();

    let revision = service.revision();
    let reply = http::post_to(
        service.port,
        "/v1/messages/count_tokens",
        None,
        &[("x-api-key", CLIENT_KEY)],
        fixture["request"]["body"].as_str().unwrap(),
    );
    let body: serde_json::Value = serde_json::from_str(&reply.body).expect("JSON rejection");
    let id = body["request_id"].as_str().unwrap_or_default();
    let shape = body.as_object().is_some_and(|v| v.len() == 3)
        && body["type"] == "error"
        && body["error"].as_object().is_some_and(|v| v.len() == 2)
        && body["error"]["type"] == "not_found_error"
        && body["error"]["message"].is_string();
    let seen = mock.seen();
    eprintln!(
        "count status={} expected_shape={shape} upstream_calls={} remaining={} revision_unchanged={}",
        reply.status,
        seen.len(),
        service.remaining(),
        service.revision() == revision
    );
    assert_eq!(reply.status, 404);
    assert!(shape);
    assert_eq!(seen.len(), 1);
    assert!(seen[0].path == fixture["upstream"][0]["target"].as_str().unwrap());
    assert_eq!(service.remaining(), 100);
    assert_eq!(service.revision(), revision);
    assert!(id.len() == 36 && http::header(&reply.head, "request-id").as_deref() == Some(id));
    assert_guarded_unavailable_count_readback(&service, id);
}

fn assert_guarded_unavailable_count_readback(service: &Service, id: &str) {
    let host = format!("127.0.0.1:{}", service.port);
    let get = |path: &str| {
        management_http::request(
            service.port,
            "GET",
            path,
            &host,
            &[("Authorization", "Bearer dummy-management-fixture")],
        )
    };
    let control = get("/admin/v0/logs/errors");
    eprintln!("guarded control status={}", control.status);
    assert_eq!(control.status, 200);
    let listing: serde_json::Value = serde_json::from_str(&control.body).unwrap();
    assert!(listing["files"].is_array());
    let path = format!("/admin/v0/logs/requests/{id}");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let observation = loop {
        let response = get(&path);
        if response.status != 404 || std::time::Instant::now() >= deadline {
            break response;
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    eprintln!("guarded observation status={}", observation.status);
    assert_eq!(observation.status, 200);
    assert_unavailable_count_observation(&observation.body);
}

fn assert_unavailable_count_observation(body: &str) {
    let rows: Vec<serde_json::Value> = body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["schema"], "obs1.v2");
    assert_eq!(rows[0]["route"], "/v1/messages/count_tokens");
    assert_eq!(rows[1]["kind"], "gateway_attempt");
    assert_eq!(rows[1]["attempt"], 1);
    assert_eq!(rows[1]["selected_target"], 1);
    assert_eq!(
        rows[2],
        json!({"seq":2,"view":"upstream_response","attempt":1,"kind":"count_neutral","rejection":{"origin":"provider","phase":"before_output","terminal":"rejected","status":404}})
    );
    assert_eq!(
        rows[3],
        json!({"seq":3,"view":"client_response","kind":"delivery","terminal":"eof"})
    );
}

#[test]
fn anthropic_count_refuses_a_destination_without_an_upstream_counter() {
    let mock = Mock::start(vec![]);
    let mut service = Service::new(&mock).managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    let response = http::post_to(
        service.port,
        "/v1/messages/count_tokens",
        None,
        &[("x-api-key", CLIENT_KEY)],
        r#"{"model":"fast","messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(response.status, 400, "{}", response.body);
    assert!(
        response.body.contains("no token-counting endpoint"),
        "{}",
        response.body
    );
    assert!(mock.seen().is_empty());
    assert_eq!(service.remaining(), 100);
}
