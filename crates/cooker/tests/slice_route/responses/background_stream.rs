//! A streamed background turn: its client reads and cancels it by the ID of `response.created`.
use super::*;

/// Starts a turn whose upstream stops after the text delta, and reads up to `response.created`.
fn begin(service: &Service) -> (BufReader<TcpStream>, String) {
    let body = r#"{"model":"fast","input":"held","background":true,"stream":true}"#;
    let mut socket = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let head = http::request_head(service.port, Some(CLIENT_KEY), body.len()).replacen(CHAT_PATH, RESPONSES_PATH, 1);
    write!(socket, "{head}{body}").unwrap();
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    loop {
        line.clear();
        assert!(stream.read_line(&mut line).unwrap() != 0, "no response.created");
        let event = line
            .strip_prefix("data: ")
            .and_then(|data| serde_json::from_str::<Value>(data).ok());
        if let Some(event) = event.filter(|event| event["type"] == "response.created") {
            return (stream, event["response"]["id"].as_str().unwrap().to_owned());
        }
    }
}

fn status(service: &Service, id: &str) -> Value {
    let reply = resource(service, "GET", id, CLIENT_KEY);
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()["status"].clone()
}

#[test]
fn streamed_background_turns_publish_cancel_or_delete_once() {
    for (action, final_status, charge) in [
        ("complete", "completed", 7),
        ("leave", "completed", 7),
        ("fail", "failed", 0),
        ("cancel", "cancelled", 0),
        ("delete", "", 0),
    ] {
        let Reply::Sse { mut events, .. } = native_sse() else {
            unreachable!()
        };
        if action == "fail" {
            events.truncate(4);
            events.push(json!({"type":"error"}).to_string());
        }
        let mock = Mock::start(vec![Reply::Sse {
            events,
            hold_before: Some(4),
            truncate: false,
        }]);
        let mut service = start(&mock);
        let (stream, id) = begin(&service);
        assert_eq!(status(&service, &id), "in_progress", "{action}");
        assert_foreign_key_sees_nothing(&service, action, &id);
        assert_eq!(status(&service, &id), "in_progress", "{action}: another key ended it");
        // Unless its client leaves, the turn is still read when it ends.
        let reader = (action != "leave").then_some(stream);
        match action {
            "cancel" => {
                for _ in 0..2 {
                    let cancelled = resource(&service, "POST", &format!("{id}/cancel"), CLIENT_KEY);
                    assert_eq!(cancelled.status, 200, "{}", cancelled.body);
                    assert_eq!(cancelled.json()["status"], "cancelled");
                }
            }
            "delete" => assert_eq!(resource(&service, "DELETE", &id, CLIENT_KEY).status, 200),
            "leave" => {
                thread::sleep(Duration::from_millis(200));
                assert_eq!(status(&service, &id), "in_progress");
            }
            _ => {}
        }
        if matches!(action, "cancel" | "delete") {
            // The attempt settles while the upstream still holds its answer back.
            assert_eq!(attempts(&service, 1).len(), 1, "{action}");
        }
        mock.release();
        let lines = attempts(&service, 1);
        assert_eq!(lines.len(), 1, "{action}: {lines:?}");
        assert_eq!(number(&lines[0], "charged"), charge, "{action}");
        if action == "delete" {
            assert_eq!(resource(&service, "GET", &id, CLIENT_KEY).status, 404);
        } else {
            assert_published_status(&service, action, &id, final_status);
        }
        drop(reader);
        assert!(service.terminate().success(), "{action}: {}", service.log());
        assert_eq!(mock.seen().len(), 1, "{action}: duplicate dispatch");
        assert_eq!(service.remaining(), 100 - charge, "{action}");
    }
}

#[test]
fn a_warm_up_over_http_is_refused_before_dispatch() {
    let mock = Mock::start(vec![]);
    let codex = format!(
        "api-keys:\n  codex:\n    - base-url: {}\n      models: [{{name: gpt-5.4, alias: fast}}]\n      keys: [{{api-key: sk-fake-codex}}]\n",
        mock.base_url(),
    );
    for upstream in [upstreams(&[up_a(&mock)]), codex] {
        let service = start_with(&upstream);
        for body in [
            r#"{"model":"fast","input":"first","generate":false}"#,
            r#"{"model":"fast","input":"first","generate":false,"stream":true}"#,
        ] {
            let reply = post(&service, body);
            assert_eq!(reply.status, 400, "{}", reply.body);
            assert_eq!(reply.json()["error"]["param"], "generate");
        }
        assert!(mock.seen().is_empty());
        assert_eq!(service.remaining(), 100);
    }
}
