//! The actual cooker listener mounts the baseline management session boundary.

use std::io::Write as _;
use std::net::TcpStream;
use std::time::Duration;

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
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, _| {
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
    assert_eq!(signed.status, 204, "{}", signed.body);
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
        ("X-Ck-Dashboard", "true"),
    ];
    assert_eq!(
        request(service.port, "GET", SESSION, "wrong.invalid", &headers).status,
        403
    );
    assert_eq!(request(service.port, "GET", SESSION, &host, &headers[..2]).status, 403);
    assert_eq!(request(service.port, "GET", SESSION, &host, &headers).status, 204);
    let revoked = request(service.port, "DELETE", SESSION, &host, &headers);
    assert_eq!(revoked.status, 204);
    assert!(header(&revoked.head, "Set-Cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(request(service.port, "GET", SESSION, &host, &headers).status, 401);
    assert!(!service.log().contains(KEY));
}

#[test]
fn management_restore_changes_admitted_keys_but_not_quota_or_the_restart_authority() {
    use serde_json::Value;

    const ADDED_KEY: &str = "new-client-fixture-key";
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {KEY}}}\naccess: {{control-keys: [{{ref: demo, key: test-control-key}}]}}\nquota: {{directory: {}}}\n",
            data.display()
        )
    });
    service.quota_init(41);
    let quota = service.data.join("quota.json");
    let original_quota = std::fs::read(&quota).unwrap();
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
    assert_eq!(std::fs::read(&quota).unwrap(), original_quota);
    assert!(service.terminate().success(), "{}", service.log());
    service.start();
    assert_eq!(export(&service).1, restored);
    assert_eq!(get_status(&service), 401);
    assert_eq!(service.remaining(), 41);
    assert_eq!(std::fs::read(quota).unwrap(), original_quota);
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

fn put_setting(service: &Service, id: &str, spec: serde_json::Value) {
    let (etag, _) = config_revision(service);
    let body = serde_json::json!({"ops": [{"op":"put", "kind":"setting", "id":id, "spec":spec}]});
    let response = post_to(
        service.port,
        "/admin/v0/config/apply",
        Some(KEY),
        &[("If-Match", &etag)],
        &body.to_string(),
    );
    assert_eq!(response.status, 200, "{}", response.body);
}

fn restore_revision(service: &Service, revision: u64) {
    let (etag, _) = config_revision(service);
    let route = format!("/admin/v0/config/revisions/{revision}/restore");
    let response = post_to(service.port, &route, Some(KEY), &[("If-Match", &etag)], "{}");
    assert_eq!(response.status, 200, "{}", response.body);
}

fn grant(service: &Service, verb: &str, count: &str) -> std::process::Output {
    std::process::Command::new(super::BIN)
        .args(["quota", verb, "--config"])
        .arg(&service.config)
        .args(["--ref", "demo", "--tokens", count])
        .output()
        .unwrap()
}

fn service_with_held_quota_usage(original: &str, uninitialized: &str) -> (Service, super::mock::Mock) {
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
    let service = Service::with_config(|port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {KEY}}}\naccess:\n  api-keys: [fixture-legacy-key]\n  control-keys:\n    - {{ref: demo, key: {original}}}\n    - {{ref: other, key: {uninitialized}}}\nquota: {{directory: {}}}\n{}",
            data.display(),
            super::upstreams(&[super::up_a(&mock)])
        )
    });
    service.quota_init(41);
    for (verb, amount) in [("top-up", "9"), ("reset", "19")] {
        let out = grant(&service, verb, amount);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!out.stdout.is_empty());
    }
    (service, mock)
}

#[test]
fn control_ref_rotation_removal_and_restore_keep_the_in_flight_debit_across_restart() {
    use super::http::assert_error;
    use super::service::field;
    use serde_json::json;

    const ORIGINAL: &str = "fixture-original-key";
    const ROTATED: &str = "fixture-rotated-key";
    const READDED: &str = "fixture-readded-key";
    const UNINITIALIZED: &str = "fixture-uninitialized-key";
    let (mut service, mock) = service_with_held_quota_usage(ORIGINAL, UNINITIALIZED);
    let saved = service.quota();
    assert_eq!((service.remaining(), service.revision()), (19, 3));
    service.start();
    let (_, original) = config_revision(&service);
    assert_error(&service.post(UNINITIALIZED, "{}"), 403, "quota_not_initialized");
    assert!(mock.seen().is_empty());
    let access = |key: Option<&str>| {
        let mut keys = vec![json!({"ref": "other", "key": UNINITIALIZED})];
        if let Some(key) = key {
            keys.insert(0, json!({"ref": "demo", "key": key}));
        }
        put_setting(&service, "access", json!({"control-keys": keys}));
    };
    access(Some(ROTATED));
    assert_eq!(service.post(ORIGINAL, "{}").status, 401);
    assert_eq!(service.quota(), saved);
    let port = service.port;
    let request = std::thread::spawn(move || {
        super::http::post(
            port,
            Some(ROTATED),
            r#"{"model":"fast","stream":true,"messages":[{"role":"user","content":"hello"}]}"#,
        )
    });
    mock.wait_for_requests(1);
    access(None);
    assert_eq!(service.post(ROTATED, "{}").status, 401);
    assert_eq!(service.quota(), saved);
    mock.release();
    let response = request.join().unwrap();
    assert_eq!(response.status, 200, "{}", response.body);
    service.wait_remaining(12);
    let lines = service.wait_lines("demo", 1);
    assert_eq!(
        lines
            .iter()
            .filter(|line| field(line, "usage").as_deref() == Some("7"))
            .count(),
        1
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| field(line, "charged").as_deref() == Some("7"))
            .count(),
        1
    );
    assert_eq!((service.remaining(), service.revision(), mock.seen().len()), (12, 4, 1));

    let settled = service.quota();
    access(Some(READDED));
    assert_eq!(service.post(READDED, "{").status, 400);
    restore_revision(&service, original);
    assert_eq!(service.post(ORIGINAL, "{}").status, 401);
    assert_eq!(service.post(ROTATED, "{}").status, 401);
    assert_eq!(service.post(READDED, "{").status, 400);
    assert_eq!(service.quota(), settled);
    assert!(service.terminate().success(), "{}", service.log());
    service.start();
    assert_eq!(service.post(READDED, "{").status, 400);
    assert_eq!(service.post(ORIGINAL, "{}").status, 401);
    assert_error(&service.post(UNINITIALIZED, "{}"), 403, "quota_not_initialized");
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(service.quota(), settled);
    assert!(service.terminate().success(), "{}", service.log());
    for secret in [KEY, ORIGINAL, ROTATED, READDED, UNINITIALIZED] {
        assert!(!service.log().contains(secret));
    }
}

#[test]
fn quota_path_publication_and_restore_cannot_bypass_the_live_config_owner() {
    use serde_json::json;

    let mut service = Service::with_config(|port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {KEY}}}\naccess: {{control-keys: [{{ref: demo, key: fixture-demo-key}}]}}\nquota: {{directory: {}}}\n",
            data.display()
        )
    });
    service.quota_init(41);
    let alternative = service.root.join("published-elsewhere");
    let file = ck_utils::JsonFile::open(&alternative, "quota.json").unwrap();
    let image = service.quota();
    file.save(&image).unwrap();
    let path = file.path().to_owned();
    drop(file);
    service.start();
    let (_, original) = config_revision(&service);
    put_setting(&service, "quota", json!({"directory": alternative}));
    // Startup still owns its initial file; the newly published file is unlocked and initialized.
    assert!(ck_utils::JsonFile::open(&service.data, "quota.json").is_err());
    drop(ck_utils::JsonFile::open(&alternative, "quota.json").unwrap());
    for verb in ["top-up", "reset"] {
        let out = grant(&service, verb, "9");
        assert!(!out.status.success(), "an offline grant bypassed the live config owner");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("is already owned"));
    }
    restore_revision(&service, original);
    assert!(service.terminate().success(), "{}", service.log());
    let out = grant(&service, "top-up", "9");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!((service.remaining(), service.revision()), (50, 2));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap(),
        image
    );
}
