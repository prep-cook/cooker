//! Stream resume, driven through the shipped HTTP listener.
use super::*;
use std::io::{Read, Write};
use std::net::TcpStream;

pub(super) const STREAM: &str = "x-ck-stream-id";
pub(super) const CURSOR: &str = "x-ck-stream-cursor";

pub(super) fn get(s: &Service, query: &str, key: Option<&str>, headers: &[(&str, &str)]) -> Response {
    let mut socket = connect_get(s, query, key, headers);
    let (head, body) = http::read_message(&mut socket).unwrap();
    http::parse(head, body)
}

fn connect_get(s: &Service, query: &str, key: Option<&str>, headers: &[(&str, &str)]) -> TcpStream {
    let mut socket = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        socket,
        "GET /v1/streams{query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
    )
    .unwrap();
    if let Some(key) = key {
        write!(socket, "Authorization: Bearer {key}\r\n").unwrap();
    }
    for (name, value) in headers {
        write!(socket, "{name}: {value}\r\n").unwrap();
    }
    write!(socket, "\r\n").unwrap();
    socket
}

#[test]
fn finished_sse_resumes_with_the_exact_suffix_after_every_cursor() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = Service::new(&mock).managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    let live = post_with(
        service.port,
        Some(CLIENT_KEY),
        &[(CURSOR, "v1.e.0")],
        &http::chat_with_usage(),
    );
    assert_eq!(live.status, 200, "{}", live.body);
    let id = header(&live.head, STREAM).expect("committed response must expose its stream ID");
    assert_eq!(id.len(), 32);
    assert_eq!(header(&live.head, CURSOR).as_deref(), Some("v1.e.0"));
    assert_eq!(header(&live.head, "cache-control").as_deref(), Some("no-store"));
    let frames: Vec<_> = live.body.split_inclusive("\n\n").collect();
    assert!(frames.len() >= 4, "{}", live.body);
    for (index, frame) in frames.iter().enumerate() {
        assert!(frame.ends_with(&format!("\nid: v1.e.{}\n\n", index + 1)), "{frame}");
    }
    for (index, _) in (0..=frames.len()).enumerate() {
        let cursor = format!("v1.e.{index}");
        let reply = get(
            &service,
            &format!("?after={cursor}"),
            Some(CLIENT_KEY),
            &[(STREAM, &id)],
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(header(&reply.head, STREAM).as_deref(), Some(id.as_str()));
        assert_eq!(header(&reply.head, CURSOR).as_deref(), Some(cursor.as_str()));
        assert_eq!(header(&reply.head, "cache-control").as_deref(), Some("no-store"));
        assert_eq!(reply.body, frames[index..].concat());
    }
    let last = get(
        &service,
        "",
        Some(CLIENT_KEY),
        &[(STREAM, &id), ("Last-Event-ID", "v1.e.1")],
    );
    assert_eq!(last.status, 200);
    assert_eq!(last.body, frames[1..].concat());
    for (query, extra) in [
        ("", None),
        ("?after=v1.e.x", None),
        ("?after=v1.b.0", None),
        ("?after=v1.e.99", None),
        ("?after=v1.e.1&after=v1.e.1", None),
        ("?after=v1.e.1", Some(("Last-Event-ID", "v1.e.2"))),
    ] {
        let mut headers = vec![(STREAM, id.as_str())];
        headers.extend(extra);
        assert_eq!(get(&service, query, Some(CLIENT_KEY), &headers).status, 400, "{query}");
    }
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(service.remaining(), 93);
    assert!(service.terminate().success(), "{}", service.log());
}

#[test]
fn finished_json_resumes_with_the_exact_byte_suffix() {
    let mock = Mock::start(vec![mock::completion(7)]);
    let mut service = Service::new(&mock).managed();
    service.limit(CLIENT_KEY, 7);
    service.start();
    let live = post_with(
        service.port,
        Some(CLIENT_KEY),
        &[(CURSOR, "v1.b.0")],
        &http::chat(false),
    );
    assert_eq!(live.status, 200, "{}", live.body);
    let id = header(&live.head, STREAM).unwrap();
    assert_eq!(header(&live.head, CURSOR).as_deref(), Some("v1.b.0"));
    assert_eq!(live.json()["choices"][0]["message"]["content"], "Hello");
    for after in [0, 1, live.body.len() / 2, live.body.len()] {
        let reply = get(
            &service,
            &format!("?after=v1.b.{after}"),
            Some(CLIENT_KEY),
            &[(STREAM, &id), ("Last-Event-ID", "ignored-for-json")],
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(header(&reply.head, "content-type").as_deref(), Some("application/json"));
        assert_eq!(reply.body, live.body[after..]);
    }
    assert_eq!(
        get(&service, "?after=v1.e.0", Some(CLIENT_KEY), &[(STREAM, &id)]).status,
        400
    );
    assert_eq!(
        get(
            &service,
            &format!("?after=v1.b.{}", live.body.len() + 1),
            Some(CLIENT_KEY),
            &[(STREAM, &id)]
        )
        .status,
        400
    );
    assert_error(&service.post(CLIENT_KEY, &http::chat(false)), 429, "insufficient_quota");
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(service.remaining(), 0);
    assert!(service.terminate().success(), "{}", service.log());
}

#[test]
fn every_unusable_identity_gets_the_same_410() {
    let mock = Mock::start(vec![sse(Some(7)), sse(Some(7))]);
    let mut service = Service::new(&mock);
    service.limit(CLIENT_KEY, 100);
    service.start();
    let live = post_with(
        service.port,
        Some(CLIENT_KEY),
        &[(CURSOR, "v1.e.0")],
        &http::chat_with_usage(),
    );
    let id = header(&live.head, STREAM).unwrap();
    let legacy = post_with(
        service.port,
        Some(LEGACY_KEY),
        &[(CURSOR, "v1.e.0")],
        &http::chat_with_usage(),
    );
    let legacy_id = header(&legacy.head, STREAM).unwrap();
    let missing = "00".repeat(16);
    let gone = get(&service, "?after=v1.e.0", Some(CLIENT_KEY), &[(STREAM, &missing)]);
    assert_eq!(gone.status, 410);
    assert_error(&gone, 410, "stream.gone");
    for query in ["?after=bad", "?after=v1.e.0", "?after=v1.b.0", ""] {
        for (key, id) in [
            (OTHER_KEY, id.as_str()),
            (CLIENT_KEY, legacy_id.as_str()),
            (CLIENT_KEY, "not-an-id"),
            (CLIENT_KEY, &id.to_ascii_uppercase()),
        ] {
            let reply = get(&service, query, Some(key), &[(STREAM, id)]);
            assert_eq!((reply.status, &reply.body), (410, &gone.body), "{id} {query}");
        }
    }
    assert_eq!(get(&service, "?after=v1.e.0", None, &[(STREAM, &id)]).status, 401);
    assert_eq!(get(&service, "?after=v1.e.0", Some(CLIENT_KEY), &[]).status, 400);
    assert_eq!(
        get(
            &service,
            "?after=v1.e.0",
            Some(CLIENT_KEY),
            &[(STREAM, &id), (STREAM, &id)]
        )
        .status,
        400
    );
    assert_eq!(
        get(&service, "?after=v1.e.0", Some(LEGACY_KEY), &[(STREAM, &legacy_id)]).body,
        legacy.body
    );
    let same_ref = get(
        &service,
        "?after=v1.e.0",
        None,
        &[(STREAM, &id), ("X-Api-Key", CLIENT_KEY)],
    );
    assert_eq!((same_ref.status, same_ref.body), (200, live.body));
    assert_eq!(mock.seen().len(), 2);
}

fn head(socket: &mut TcpStream) -> String {
    let mut data = Vec::new();
    while !data.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        data.push(byte[0]);
    }
    String::from_utf8(data).unwrap()
}

#[test]
fn live_resume_follows_the_producer_after_disconnect_without_another_debit() {
    const ADMIN: &str = "resume-fixture-manager";
    let mut reply = sse(Some(7));
    let Reply::Sse { hold_before, .. } = &mut reply else {
        unreachable!()
    };
    *hold_before = Some(1);
    let mock = Mock::start(vec![reply]);
    let mut service = Service::configured(
        true,
        &format!(
            "management: {{secret-key: {ADMIN}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\n{}",
            upstreams(&[up_a(&mock)]),
        ),
    );
    service.limit(CLIENT_KEY, 7);
    service.start();
    let mut live = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    live.set_read_timeout(Some(WAIT)).unwrap();
    let body = http::chat_with_usage();
    write!(
        live,
        "{}{body}",
        http::request_head_with(service.port, Some(CLIENT_KEY), &[(CURSOR, "v1.e.0")], body.len())
    )
    .unwrap();
    let id = header(&head(&mut live), STREAM).expect("committed response stream ID");
    let mut raw = Vec::new();
    let first = loop {
        let mut buf = [0; 512];
        let n = live.read(&mut buf).unwrap();
        assert!(n > 0, "the initial client missed its first event");
        raw.extend_from_slice(&buf[..n]);
        let prefix = http::dechunk_partial(&raw);
        if prefix.ends_with(b"id: v1.e.1\n\n") {
            break prefix;
        }
    };
    drop(live);
    assert_eq!(
        get(&service, "?after=v1.e.9", Some(CLIENT_KEY), &[(STREAM, &id)]).status,
        400
    );
    let mut resumed = connect_get(&service, "?after=v1.e.1", Some(CLIENT_KEY), &[(STREAM, &id)]);
    let resumed_head = head(&mut resumed);
    assert!(resumed_head.starts_with("HTTP/1.1 200"), "{resumed_head}");
    assert_eq!(header(&resumed_head, CURSOR).as_deref(), Some("v1.e.1"));
    assert_eq!(service.remaining(), 7);
    mock.release();
    let mut raw = Vec::new();
    resumed.read_to_end(&mut raw).unwrap();
    let tail = http::dechunk(&raw).expect("live suffix has a clean terminal");
    assert!(String::from_utf8_lossy(&tail).contains("[DONE]"));
    let after = get(&service, "?after=v1.e.0", Some(CLIENT_KEY), &[(STREAM, &id)]);
    assert_eq!(after.status, 200);
    assert_eq!(after.body.as_bytes(), [first, tail].concat());
    assert_error(&service.post(CLIENT_KEY, &body), 429, "insufficient_quota");
    let usage = super::management_http::request(
        service.port,
        "POST",
        "/admin/v0/usage/queue/drain?count=10",
        &format!("127.0.0.1:{}", service.port),
        &[("Authorization", &format!("Bearer {ADMIN}"))],
    );
    assert_eq!(usage.status, 200, "{}", usage.body);
    let records = usage.json();
    let records = records["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["tokens"]["total_tokens"], 7);
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(service.remaining(), 0);
    assert!(service.terminate().success(), "{}", service.log());
}
