//! Exercise the real cooker listener and its shared HTTP/RESP usage queue.

use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

const MANAGER: &str = "fixture-resp-management";
const USAGE: &str = "/admin/v0/usage/queue/drain?count=10";

fn connect(service: &Service) -> BufReader<TcpStream> {
    let socket = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    BufReader::new(socket)
}

fn command<T: Write>(conn: &mut T, args: &[&str]) {
    write!(conn, "*{}\r\n", args.len()).unwrap();
    for arg in args {
        write!(conn, "${}\r\n{arg}\r\n", arg.len()).unwrap();
    }
    conn.flush().unwrap();
}

fn line(conn: &mut impl BufRead) -> String {
    let mut text = String::new();
    conn.read_line(&mut text).unwrap();
    text
}

fn raw_bulk(conn: &mut impl BufRead) -> Vec<u8> {
    let head = line(conn);
    let len: usize = head.strip_prefix('$').unwrap().trim().parse().unwrap();
    let mut buf = vec![0; len + 2];
    conn.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[len..], b"\r\n");
    buf.truncate(len);
    buf
}

fn bulk(conn: &mut impl BufRead) -> serde_json::Value {
    serde_json::from_slice(&raw_bulk(conn)).unwrap()
}

fn subscribe(conn: &mut BufReader<TcpStream>, channel: &str) {
    command(conn.get_mut(), &["AUTH", MANAGER]);
    assert_eq!(line(conn), "+OK\r\n");
    command(conn.get_mut(), &["SUBSCRIBE", channel]);
    assert_eq!(line(conn), "*3\r\n");
    assert_eq!(raw_bulk(conn), b"subscribe");
    assert_eq!(raw_bulk(conn), channel.as_bytes());
    assert_eq!(line(conn), ":1\r\n");
}

fn message(conn: &mut impl BufRead, channel: &str) -> serde_json::Value {
    assert_eq!(line(conn), "*3\r\n");
    assert_eq!(raw_bulk(conn), b"message");
    assert_eq!(raw_bulk(conn), channel.as_bytes());
    bulk(conn)
}

fn start(mock: &Mock, secret: &str) -> Service {
    start_with(secret, &upstreams(&[up_a(mock)]))
}

fn start_with(secret: &str, tail: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: '{secret}'}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}\nquota: {{directory: {}}}\n{tail}",
            data.display(),
        )
    });
    service.quota_init(100);
    service.start();
    service
}

#[test]
fn resp_listener_uses_the_http_listener_and_the_single_usage_queue() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = start(&mock, MANAGER);
    let reply = ask(&service, "fast", None, 1);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let mut resp = connect(&service);
    command(resp.get_mut(), &["LPOP", "usage"]);
    assert_eq!(line(&mut resp), "-NOAUTH Authentication required.\r\n");
    command(resp.get_mut(), &["AUTH", CLIENT_KEY]);
    assert!(line(&mut resp).starts_with("-ERR "));
    command(resp.get_mut(), &["AUTH", "manager", MANAGER]);
    assert_eq!(line(&mut resp), "+OK\r\n");
    command(resp.get_mut(), &["RPOP", "usage", "10"]);
    assert_eq!(line(&mut resp), "*1\r\n");
    let record = bulk(&mut resp);
    assert_eq!(record["tokens"]["total_tokens"], 7);
    assert_eq!(record["control_ref"], "demo");
    assert!(!record.to_string().contains(CLIENT_KEY));
    // Existing privileged HTTP usage metadata includes the upstream account source.
    assert_eq!(record["source"], KEY_A);
    assert!(!record.to_string().contains(MANAGER));
    assert!(!service.log().contains(KEY_A));
    let empty = super::management_http::request(
        service.port,
        "POST",
        USAGE,
        "localhost",
        &[("Authorization", &format!("Bearer {MANAGER}"))],
    );
    assert_eq!(empty.status, 200);
    assert_eq!(empty.body.trim(), r#"{"records":[]}"#);
    assert_eq!(mock.seen().len(), 1);
    assert!(service.terminate().success(), "{}", service.log());
    assert_eq!(service.remaining(), 93);
}

#[test]
fn resp_subscribers_receive_usage_instead_of_a_second_queue_record() {
    let mock = Mock::start(vec![sse(Some(7)), sse(Some(7))]);
    let mut service = start(&mock, MANAGER);
    let mut resp = connect(&service);
    subscribe(&mut resp, "usage");
    assert_eq!(message(&mut resp, "usage"), json!({"support_refresh":true}));
    let reply = ask(&service, "fast", None, 1);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let record = message(&mut resp, "usage");
    assert_eq!(record["tokens"]["total_tokens"], 7);
    assert_eq!(record["control_ref"], "demo");
    assert!(!record.to_string().contains(CLIENT_KEY));
    assert_eq!(record["source"], KEY_A);
    assert!(!service.log().contains(KEY_A));

    command(resp.get_mut(), &["PING", "probe"]);
    assert_eq!(line(&mut resp), "*2\r\n");
    assert_eq!(raw_bulk(&mut resp), b"pong");
    assert_eq!(raw_bulk(&mut resp), b"probe");
    command(resp.get_mut(), &["UNSUBSCRIBE", "usage"]);
    assert_eq!(line(&mut resp), "*3\r\n");
    assert_eq!(raw_bulk(&mut resp), b"unsubscribe");
    assert_eq!(raw_bulk(&mut resp), b"usage");
    assert_eq!(line(&mut resp), ":0\r\n");
    assert_eq!(line(&mut resp), "");

    let usage = || {
        super::management_http::request(
            service.port,
            "POST",
            USAGE,
            "localhost",
            &[("Authorization", &format!("Bearer {MANAGER}"))],
        )
    };
    let empty = usage();
    assert_eq!((empty.status, empty.body.trim()), (200, r#"{"records":[]}"#));
    let reply = ask(&service, "fast", None, 2);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let queued = usage();
    assert_eq!(queued.status, 200);
    let records: Vec<serde_json::Value> = serde_json::from_value(queued.json()["records"].take()).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["tokens"]["total_tokens"], 7);
    assert_ne!(record["execution_id"], records[0]["execution_id"]);
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 86);
}

#[test]
fn resp_management_disabled_does_not_accept_a_local_password() {
    let mock = Mock::start(vec![]);
    let mut service = start(&mock, "");
    let mut resp = connect(&service);
    let _ = resp.get_mut().write_all(b"*2\r\n$4\r\nAUTH\r\n$5\r\nlocal\r\n");
    let closed = resp.read(&mut [0]);
    assert!(
        matches!(&closed, Ok(0))
            || closed
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset),
        "{closed:?}"
    );
    let reply = super::management_http::request(service.port, "GET", "/healthz", "localhost", &[]);
    assert_eq!(reply.status, 200);
    assert!(service.terminate().success());
}

#[test]
fn resp_wrong_keys_share_the_management_ip_ban() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = start(&mock, MANAGER);
    assert_eq!(ask(&service, "fast", None, 1).status, 200);
    let mut resp = connect(&service);
    for _ in 0..5 {
        command(resp.get_mut(), &["AUTH", CLIENT_KEY]);
        assert_eq!(line(&mut resp), "-ERR invalid management key\r\n");
    }
    command(resp.get_mut(), &["LPOP", "usage"]);
    assert!(line(&mut resp).starts_with("-ERR IP banned due to too many failed attempts"));
    let denied = super::management_http::request(
        service.port,
        "POST",
        USAGE,
        "localhost",
        &[("Authorization", &format!("Bearer {MANAGER}"))],
    );
    assert_eq!(denied.status, 403);
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 93);
}

#[test]
fn resp_and_sniff_shutdown_do_not_cut_a_committed_http_response() {
    let mut reply = sse(Some(7));
    if let Reply::Sse { hold_before, .. } = &mut reply {
        *hold_before = Some(1);
    }
    let mock = Mock::start(vec![reply]);
    let mut service = start(&mock, MANAGER);
    let mut idle = connect(&service);
    let mut sub = connect(&service);
    subscribe(&mut sub, "usage");
    assert_eq!(message(&mut sub, "usage"), json!({"support_refresh":true}));
    let mut http = connect(&service);
    let payload = body("fast", 1);
    http.get_mut()
        .write_all(http::request_head(service.port, Some(CLIENT_KEY), payload.len()).as_bytes())
        .unwrap();
    http.get_mut().write_all(payload.as_bytes()).unwrap();
    assert!(line(&mut http).starts_with("HTTP/1.1 200 "));
    service.send_term();
    // These connections are closed before the held HTTP producer is released.
    assert_eq!(idle.read(&mut [0]).unwrap(), 0);
    assert_eq!(line(&mut sub), "");
    assert!(service.running());
    mock.release();
    let mut response = String::new();
    http.read_to_string(&mut response).unwrap();
    assert!(response.contains("[DONE]"), "{response}");
    assert!(service.wait_exit(WAIT).success(), "{}", service.log());
    assert_eq!(service.remaining(), 93);
    assert_eq!(mock.seen().len(), 1);
}

const REFUSED: &str = "fixture-count-endpoint";
const KIMI: &str = "kimi.json";
const KIMI_TOKEN: &str = "fixture-kimi-access";

fn invalid(message: &str) -> String {
    json!({"error": {"message": message, "type": "invalid_request_error"}}).to_string()
}

fn kimi(mock: &Mock, priority: u8) -> String {
    json!({
        "type": "kimi", "access_token": KIMI_TOKEN, "refresh_token": "fixture-kimi-refresh", "device_id": "fixture",
        "base_url": format!("{}/coding", mock.base_url().trim_end_matches("/v1")), "priority": priority,
        "request_scoped_errors": [{"status": 404, "match": [REFUSED], "action": "stop"}],
    })
    .to_string()
}

/// A service whose only upstream is the Kimi file credential.
fn start_kimi(mock: &Mock) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: '{MANAGER}'}}\naccess: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}\nquota: {{directory: {}}}\n",
            data.display(),
        )
    });
    service.quota_init(100);
    let database = service.root.join("cooker.db");
    let (store, _) = cooker::load_config(&database, &service.config, cooker::FirstImport::Required).unwrap();
    let db = ck_server::store::credential_store::CredentialDb::initialize(store).unwrap();
    db.save(&db.auth_dir().join(KIMI), kimi(mock, 0).as_bytes()).unwrap();
    drop(db);
    service.start();
    service
}

fn assert_no_secrets(event: &serde_json::Value) {
    let text = event.to_string();
    for secret in [KEY_A, KEY_B, KIMI_TOKEN, CLIENT_KEY, MANAGER, "question"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

/// `up-a` refuses the first request, `up-b` serves it, the second request finds `up-a`
/// cooling, and `up-b` refuses the third. Returns the balance left and what each upstream
/// received.
fn failover(subscribed: bool) -> (u64, usize, usize) {
    let refusal = r#"{"error":{"message":"account suspended","type":"permission_error"}}"#;
    let (a, b) = (
        Mock::start(vec![Reply::Json(403, refusal.into())]),
        Mock::start(vec![sse(Some(7)), sse(Some(7)), Reply::Json(400, invalid("next"))]),
    );
    let mut service = start_with(MANAGER, &two(ORDER, &a, &b));
    let mut errors = subscribed.then(|| {
        let mut conn = connect(&service);
        subscribe(&mut conn, "errors");
        conn
    });
    for n in 1..=2 {
        assert_done(&ask(&service, "fast", None, n));
    }
    assert_eq!(ask(&service, "fast", None, 3).status, 400);
    if let Some(conn) = &mut errors {
        let event = message(conn, "errors");
        assert_eq!(event["status_code"], 403, "{event}");
        assert_eq!(event["body"], refusal, "{event}");
        assert_eq!(event["model"], "fast", "{event}");
        // The state after the failure was recorded.
        let status = &event["auth_status"];
        assert_eq!(
            (&status["status"], &status["unavailable"]),
            (&json!("error"), &json!(true))
        );
        assert!(status["next_retry_after"].is_string(), "{event}");
        assert_no_secrets(&event);
        // Events keep their order, so a second one for the first failure would come here.
        assert_eq!(message(conn, "errors")["body"], invalid("next"));
    }
    drop(errors);
    assert!(service.terminate().success(), "{}", service.log());
    (service.remaining(), a.seen().len(), b.seen().len())
}

#[test]
fn resp_errors_report_a_failed_attempt_without_changing_charge_or_cooldown() {
    let expected = (86, 1, 3);
    assert_eq!(failover(false), expected);
    assert_eq!(failover(true), expected);
}

#[test]
fn resp_errors_are_not_replayed_to_a_new_subscriber() {
    let replies = ["first", "unwatched", "third"].map(|m| Reply::Json(400, invalid(m)));
    let mock = Mock::start(replies.into());
    let mut service = start(&mock, MANAGER);
    let refused = |n| assert_eq!(ask(&service, "fast", None, n).status, 400);
    let next = |conn: &mut BufReader<TcpStream>| message(conn, "errors")["body"].clone();

    let mut conn = connect(&service);
    subscribe(&mut conn, "errors");
    refused(1);
    assert_eq!(next(&mut conn), invalid("first"));
    command(conn.get_mut(), &["UNSUBSCRIBE", "errors"]);
    assert_eq!(line(&mut conn), "*3\r\n");
    let mut rest = String::new();
    conn.read_to_string(&mut rest).unwrap();

    refused(2);
    let mut conn = connect(&service);
    subscribe(&mut conn, "errors");
    refused(3);
    assert_eq!(next(&mut conn), invalid("third"));
    assert_eq!(mock.seen().len(), 3);
    drop(conn);
    assert!(service.terminate().success(), "{}", service.log());
    assert_eq!(service.remaining(), 100);
}

#[test]
fn resp_errors_skip_an_attempt_whose_credential_was_replaced() {
    let mock = Mock::start(vec![
        Reply::HeldJson(400, invalid("stale")),
        Reply::Json(400, invalid("current")),
    ]);
    let mut service = start_kimi(&mock);
    let mut conn = connect(&service);
    subscribe(&mut conn, "errors");
    thread::scope(|scope| {
        let held = scope.spawn(|| ask(&service, "kimi-k2.8", None, 1).status);
        mock.wait_for_requests(1);
        use sha2::Digest as _;
        let stored = format!("\"{:x}\"", sha2::Sha256::digest(kimi(&mock, 0)));
        let replaced = http::post_to(
            service.port,
            &format!("/admin/v0/credentials?name={KIMI}"),
            None,
            &[("Authorization", &format!("Bearer {MANAGER}")), ("If-Match", &stored)],
            &kimi(&mock, 1),
        );
        assert_eq!(replaced.status, 200, "{}", replaced.body);
        mock.release();
        assert_eq!(held.join().unwrap(), 400);
    });
    assert_eq!(ask(&service, "kimi-k2.8", None, 2).status, 400);
    let event = message(&mut conn, "errors");
    assert_eq!(event["body"], invalid("current"), "{event}");
    assert_eq!((&event["auth_id"], &event["provider"]), (&json!(KIMI), &json!("kimi")));
    assert_eq!(mock.seen().len(), 2);
    drop(conn);
    assert!(service.terminate().success(), "{}", service.log());
}

#[test]
fn resp_errors_report_a_neutral_count_rejection() {
    let refusal = json!({"error": {"message": format!("{REFUSED} unavailable")}}).to_string();
    let mock = Mock::start(vec![
        Reply::Json(404, refusal.clone()),
        Reply::Json(400, invalid("next")),
    ]);
    let mut service = start_kimi(&mock);
    let mut conn = connect(&service);
    subscribe(&mut conn, "errors");
    let reply = http::post_to(
        service.port,
        "/v1/messages/count_tokens",
        None,
        &[("x-api-key", CLIENT_KEY)],
        r#"{"model":"kimi-k2.8","messages":[{"role":"user","content":"question"}]}"#,
    );
    assert_eq!(reply.status, 404, "{}", reply.body);
    let event = message(&mut conn, "errors");
    assert_eq!((&event["status_code"], &event["body"]), (&json!(404), &json!(refusal)));
    assert_eq!(
        event["auth_status"],
        json!({"status": "active", "disabled": false, "unavailable": false})
    );
    assert_no_secrets(&event);
    assert_eq!(ask(&service, "kimi-k2.8", None, 1).status, 400);
    assert_eq!(message(&mut conn, "errors")["body"], invalid("next"));
    drop(conn);
    assert!(service.terminate().success(), "{}", service.log());
    assert_eq!(service.remaining(), 100);
}
