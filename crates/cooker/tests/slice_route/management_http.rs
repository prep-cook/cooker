//! The actual cooker listener mounts the baseline management session boundary.

use std::io::Write as _;
use std::net::TcpStream;
use std::time::Duration;

use super::CLIENT_KEY;
use super::http::{Response, header, parse, post_to, read_message};
use super::service::Service;

const SESSION: &str = "/admin/v0/session";
const KEY: &str = "dummy-management-fixture";

pub(super) fn request(port: u16, method: &str, path: &str, host: &str, headers: &[(&str, &str)]) -> Response {
    let mut connection = TcpStream::connect(("127.0.0.1", port)).unwrap();
    connection.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    write!(
        connection,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let (head, body) = read_message(&mut connection).expect("HTTP reply");
    parse(head, body)
}

#[test]
fn management_sign_in_requires_a_same_origin_request_and_sets_a_private_cookie() {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!("server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {KEY}}}\n")
    });
    service.start();
    let denied = post_to(service.port, SESSION, None, &[], "{}");
    assert_eq!(denied.status, 401, "{}", denied.body);
    let denied = post_to(
        service.port,
        SESSION,
        Some(KEY),
        &[("Origin", "https://outside.invalid")],
        "{}",
    );
    assert_eq!(denied.status, 403, "{}", denied.body);
    assert!(header(&denied.head, "Set-Cookie").is_none());
    let origin = format!("http://127.0.0.1:{}", service.port);
    let signed = post_to(service.port, SESSION, Some(KEY), &[("Origin", &origin)], "{}");
    assert_eq!(signed.status, 200);
    let token = signed.json()["dashboard_token"].as_str().unwrap().to_owned();
    let cookie = header(&signed.head, "Set-Cookie").expect("management session cookie");
    assert!(cookie.starts_with("cooker_session="));
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Strict"));
    assert_eq!(header(&signed.head, "Cache-Control").as_deref(), Some("no-store"));
    assert!(!cookie.contains(KEY));
    let host = format!("127.0.0.1:{}", service.port);
    let cookie = cookie.split(';').next().unwrap();
    let headers = [
        ("Origin", origin.as_str()),
        ("Cookie", cookie),
        ("X-Ck-Dashboard", token.as_str()),
    ];
    assert_eq!(
        request(service.port, "GET", SESSION, "wrong.invalid", &headers).status,
        403
    );
    assert_eq!(request(service.port, "GET", SESSION, &host, &headers[..2]).status, 401);
    assert_eq!(request(service.port, "GET", SESSION, &host, &headers).status, 204);
    let revoked = request(service.port, "DELETE", SESSION, &host, &headers);
    assert_eq!(revoked.status, 204);
    assert!(header(&revoked.head, "Set-Cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(request(service.port, "GET", SESSION, &host, &headers).status, 401);
    assert!(!service.log().contains(KEY));
    assert!(!service.log().contains(&token), "the log holds the secret of a session");
}

#[test]
fn management_restore_changes_admitted_keys_but_not_the_counts_or_the_restart_authority() {
    use serde_json::Value;

    const ADDED_KEY: &str = "new-client-fixture-key";
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {KEY}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\n",
        )
    });
    service.limit(CLIENT_KEY, 0);
    service.start();
    let host = format!("127.0.0.1:{}", service.port);
    let export = |service: &Service| {
        let auth = format!("Bearer {KEY}");
        let response = request(
            service.port,
            "GET",
            "/admin/v0/config/export",
            &host,
            &[("Authorization", &auth)],
        );
        assert_eq!(response.status, 200, "{}", response.body);
        let etag = header(&response.head, "ETag").unwrap();
        let value: Value = serde_json::from_str(&response.body).unwrap();
        (etag, value["revision"].as_u64().unwrap())
    };
    let get_status =
        |service: &Service| post_to(service.port, "/v1/chat/completions", Some(ADDED_KEY), &[], "{}").status;
    let (before, rev) = export(&service);
    assert_eq!(get_status(&service), 401);
    let body = serde_json::json!({"ops": [{"op":"put", "kind":"client-key", "id":"added", "spec":{"key":ADDED_KEY}}]})
        .to_string();
    let applied = post_to(
        service.port,
        "/admin/v0/config/apply",
        Some(KEY),
        &[("If-Match", &before)],
        &body,
    );
    assert_eq!(applied.status, 200, "{}", applied.body);
    assert_eq!(get_status(&service), 400, "valid key reaches the inference boundary");
    let (after, added) = export(&service);
    assert!(added > rev);
    assert!(!applied.body.contains(ADDED_KEY));
    let route = format!("/admin/v0/config/revisions/{rev}/restore");
    let stale = post_to(service.port, &route, Some(KEY), &[("If-Match", &before)], "{}");
    assert_eq!(stale.status, 412, "{}", stale.body);
    assert_eq!(export(&service).1, added);
    assert_eq!(get_status(&service), 400);
    let restored = post_to(service.port, &route, Some(KEY), &[("If-Match", &after)], "{}");
    assert_eq!(restored.status, 200, "{}", restored.body);
    let (_, restored) = export(&service);
    assert!(restored > added);
    assert_eq!(get_status(&service), 401);
    assert_eq!(service.used(CLIENT_KEY), 1);
    assert!(service.terminate().success(), "{}", service.log());
    service.start();
    assert_eq!(export(&service).1, restored);
    assert_eq!(get_status(&service), 401);
    assert_eq!(service.saved_used(CLIENT_KEY), 1);
    for secret in [KEY, ADDED_KEY] {
        assert!(!service.log().contains(secret));
    }
}

fn config_revision(service: &Service) -> (String, u64) {
    let host = format!("127.0.0.1:{}", service.port);
    let auth = format!("Bearer {KEY}");
    let response = request(
        service.port,
        "GET",
        "/admin/v0/config/export",
        &host,
        &[("Authorization", &auth)],
    );
    assert_eq!(response.status, 200, "{}", response.body);
    let revision: serde_json::Value = serde_json::from_str(&response.body).unwrap();
    (
        header(&response.head, "ETag").unwrap(),
        revision["revision"].as_u64().unwrap(),
    )
}

const SECOND: &str = "fixture-second-key";

/// Applies one change to the client key `key-1`: its new spec, or its deletion.
fn change_key(service: &Service, spec: Option<serde_json::Value>) {
    let (etag, _) = config_revision(service);
    let op = match spec {
        Some(spec) => serde_json::json!({"op":"put", "kind":"client-key", "id":"key-1", "spec":spec}),
        None => serde_json::json!({"op":"delete", "kind":"client-key", "id":"key-1"}),
    };
    let response = post_to(
        service.port,
        "/admin/v0/config/apply",
        Some(KEY),
        &[("If-Match", &etag)],
        &serde_json::json!({"ops": [op]}).to_string(),
    );
    assert_eq!(response.status, 200, "{}", response.body);
}

/// A service whose key [`CLIENT_KEY`] has a limit of 19, over a reply that holds its usage back.
fn service_with_held_usage() -> (Service, super::mock::Mock) {
    use super::mock::{Mock, Reply, chunk, usage_chunk};

    let mock = Mock::start(vec![Reply::Sse {
        events: vec![
            chunk("hello", false),
            chunk("", true),
            usage_chunk(4, 3, 7),
            "[DONE]".into(),
        ],
        hold_before: Some(1),
        truncate: false,
    }]);
    let service = Service::with_config(|port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {KEY}}}\naccess: {{api-keys: [{CLIENT_KEY}, {SECOND}]}}\n{}",
            super::upstreams(&[super::up_a(&mock)])
        )
    });
    service.limit(CLIENT_KEY, 19);
    (service, mock)
}

/// The count belongs to the resource: it stays over a new value and a restart, and a charge that
/// was under way settles on it. It goes with the resource.
#[test]
fn a_new_value_keeps_the_count_and_a_deletion_drops_it() {
    use serde_json::json;

    const ROTATED: &str = "fixture-rotated-key";
    const READDED: &str = "fixture-readded-key";
    let limited = |key: &str| Some(json!({"key": key, "limit": {"tokens": 19, "reset": "never"}}));
    let ask = |port, key| {
        std::thread::spawn(move || {
            super::http::post(
                port,
                Some(key),
                r#"{"model":"fast","stream":true,"messages":[{"role":"user","content":"hello"}]}"#,
            )
        })
    };
    let (mut service, mock) = service_with_held_usage();
    service.start();
    let request = ask(service.port, CLIENT_KEY);
    mock.wait_for_requests(1);
    change_key(&service, limited(ROTATED));
    assert_eq!(service.post(CLIENT_KEY, "{}").status, 401);
    assert_eq!(service.post(ROTATED, "{").status, 400);
    mock.release();
    assert_eq!(request.join().unwrap().status, 200);
    service.wait_remaining(12);
    assert!(service.terminate().success(), "{}", service.log());
    service.start();
    assert_eq!(service.post(ROTATED, "{").status, 400);
    assert_eq!(service.saved_used(CLIENT_KEY), 7);

    // The second request is held until the third arrives.
    mock.rendezvous(3);
    let request = ask(service.port, ROTATED);
    mock.wait_for_requests(2);
    change_key(&service, None);
    assert_eq!(service.post(ROTATED, "{}").status, 401);
    // The key is gone from the server's list; the change removed its record from the database.
    assert_eq!(service.saved_used(CLIENT_KEY), 0);
    assert_eq!(ask(service.port, SECOND).join().unwrap().status, 200);
    assert_eq!(request.join().unwrap().status, 200);
    service.wait_lines("demo", 2);
    change_key(&service, limited(READDED));
    assert_eq!(service.post(READDED, "{").status, 400);
    assert_eq!(service.used(CLIENT_KEY), 0);
    assert!(service.terminate().success(), "{}", service.log());
    assert_eq!(service.saved_used(CLIENT_KEY), 0);
    for secret in [KEY, CLIENT_KEY, ROTATED, READDED] {
        assert!(!service.log().contains(secret));
    }
}
