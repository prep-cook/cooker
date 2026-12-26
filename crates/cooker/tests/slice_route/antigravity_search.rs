//! The web search probe of Antigravity logins in the running server: a search request is sent
//! with the search tool for a model that only the probe marks.

use std::time::Instant;

use serde_json::{Value, json};

use super::*;

const MANAGEMENT_KEY: &str = "dummy-search-probe-management";
/// The pinned catalog does not mark it as searching the web.
const MODEL: &str = "claude-sonnet-4-6";

fn answer() -> Reply {
    let event = json!({"response": {
        "candidates": [{"content": {"role": "model", "parts": [{"text": "hi"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 3, "totalTokenCount": 5},
        "responseId": "r1"}, "traceId": "t"});
    Reply::Sse {
        events: vec![event.to_string()],
        hold_before: None,
        truncate: false,
    }
}

/// Sends a Claude search request and returns what the upstream got for it.
fn search(service: &Service, mock: &Mock) -> Value {
    mock.push(answer());
    let body = json!({"model": MODEL, "max_tokens": 100, "messages": [{"role": "user", "content": "news"}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]});
    let reply = http::post_to(service.port, "/v1/messages", None, &[], &body.to_string());
    assert_eq!(reply.status, 200, "{}\n{}", reply.body, service.log());
    upstream_body(mock.seen().last().unwrap())
}

/// Searches until the request carries the tool: the probe runs in the background.
fn searches_with_the_tool(service: &Service, mock: &Mock) {
    let deadline = Instant::now() + WAIT;
    loop {
        let sent = search(service, mock);
        if sent["requestType"] == "web_search" {
            assert!(sent["request"]["tools"][0]["googleSearch"].is_object(), "{sent}");
            return;
        }
        assert!(Instant::now() < deadline, "no search tool: {sent}\n{}", service.log());
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_login_is_probed_after_its_upload_and_at_the_next_start() {
    let mock = Mock::start(Vec::new());
    mock.searchable(&[MODEL]);
    let mut service = Service::configured(false, &format!("management: {{secret-key: {MANAGEMENT_KEY}}}\n"));
    service.start();
    let login = json!({"type": "antigravity", "access_token": "fake-access", "refresh_token": "fake-refresh",
        "base_url": mock.base_url().trim_end_matches("/v1"), "expired": "2099-01-01T00:00:00Z",
        "project_id": "p", "email": "a@example.invalid"});
    let reply = http::post_to(
        service.port,
        "/admin/v0/credentials?name=search.json",
        Some(MANAGEMENT_KEY),
        &[("If-None-Match", "*")],
        &login.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    searches_with_the_tool(&service, &mock);
    assert_eq!(mock.probes()[0].auth.as_deref(), Some("Bearer fake-access"));

    assert!(service.terminate().success(), "{}", service.log());
    let before = mock.probes().len();
    service.start();
    // No request yet: the start alone probes.
    let deadline = Instant::now() + WAIT;
    while mock.probes().len() == before {
        assert!(Instant::now() < deadline, "not probed at start\n{}", service.log());
        thread::sleep(Duration::from_millis(20));
    }
    searches_with_the_tool(&service, &mock);
}
