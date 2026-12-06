//! Source: crates/ck-server/tests/resp_protocol.rs@546ca49d (wire helpers and contracts).
//! Exercise the real cooker listener and its shared HTTP/RESP usage queue.

use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

const MANAGER: &str = "fixture-resp-management";
const USAGE: &str = "/v8/management/observability/usage/queue?count=10";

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
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: '{secret}'}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}\nquota: {{directory: {}}}\n{}",
            data.display(),
            upstreams(&[up_a(mock)]),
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
        "GET",
        USAGE,
        "localhost",
        &[("Authorization", &format!("Bearer {MANAGER}"))],
    );
    assert_eq!(empty.status, 200);
    assert_eq!(empty.body.trim(), "[]");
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
            "GET",
            USAGE,
            "localhost",
            &[("Authorization", &format!("Bearer {MANAGER}"))],
        )
    };
    let empty = usage();
    assert_eq!((empty.status, empty.body.trim()), (200, "[]"));
    let reply = ask(&service, "fast", None, 2);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let queued = usage();
    assert_eq!(queued.status, 200);
    let records: Vec<serde_json::Value> = serde_json::from_str(&queued.body).unwrap();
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
        "GET",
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
