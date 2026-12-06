//! Source: prep-cook/cooker 546ca49d crates/ck-server/tests/{media_go,stream_media}.rs.
use super::*;

const MANAGER: &str = "speech-fixture-manager";
const SPEECH: &str = "/v1/audio/speech";
const TTS: &str = "/v1/tts";

fn start(primary: &Mock, backup: &Mock) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            r#"server: {{host: 127.0.0.1, port: {port}}}
management: {{secret-key: {MANAGER}}}
observability: {{usage: {{usage-statistics-enabled: true}}}}
access:
  control-keys:
    - {{ref: demo, key: {CLIENT_KEY}}}
    - {{ref: other, key: {UNINITIALIZED_KEY}}}
quota:
  directory: {}
routing:
  providers:
    order: [first, second]
  retry:
    request-retry: 2
api-keys:
  xai:
    - name: first
      base-url: {}
      keys: [{{api-key: speech-first}}]
      models: [{{name: grok-tts}}, {{name: grok-voice-tts-1.0}}]
    - name: second
      base-url: {}
      keys: [{{api-key: speech-second}}]
      models: [{{name: grok-tts}}, {{name: grok-voice-tts-1.0}}]
"#,
            data.display(),
            primary.base_url(),
            backup.base_url()
        )
    });
    service.quota_init(100);
    service.quota_init_for("other", 20);
    service.start();
    service
}

#[test]
fn speech_http_restores_both_baseline_paths() {
    let primary = Mock::start(vec![Reply::Json(200, "audio-bytes".into()); 2]);
    let backup = Mock::start(vec![]);
    let service = start(&primary, &backup);
    for path in [SPEECH, TTS] {
        let reply = http::post_to(service.port, path, Some(CLIENT_KEY), &[], r#"{"input":"hello"}"#);
        assert_eq!(reply.status, 200, "{path}: {}", reply.body);
        assert_eq!(reply.body, "audio-bytes");
    }
    let sent = primary.seen();
    assert_eq!(sent.len(), 2);
    for call in sent {
        assert_eq!(call.path, "/v1/tts");
        assert_eq!(
            upstream_body(&call),
            json!({"text":"hello","voice_id":"eve","language":"auto"})
        );
    }
    assert!(backup.seen().is_empty());
}

const AUDIO: &[u8] = b"RIFF\x00\xff\x80\x01WAVE\x00\x03\x04\xfe";
const INPUT: &str =
    r#"{"model":"TTS-1-HD","input":" wave ","voice":"alloy","language":" en ","response_format":" WAV ","speed":1.25}"#;

fn audio(chunks: Vec<&'static [u8]>, hold_before: Option<usize>, truncate: bool) -> Reply {
    Reply::Audio {
        chunks,
        hold_before,
        truncate,
    }
}

fn wire(port: u16, method: &str, path: &str, key: &str, headers: &[(&str, &str)], body: &str) -> std::net::TcpStream {
    use std::io::Write;
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(socket, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n", body.len()).unwrap();
    for (name, value) in headers {
        write!(socket, "{name}: {value}\r\n").unwrap();
    }
    write!(socket, "\r\n{body}").unwrap();
    socket
}

fn status(head: &str) -> u16 {
    head.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn records(service: &Service) -> Vec<serde_json::Value> {
    let reply = super::management_http::request(
        service.port,
        "GET",
        "/v8/management/observability/usage/queue?count=10",
        &format!("127.0.0.1:{}", service.port),
        &[("Authorization", &format!("Bearer {MANAGER}"))],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

#[test]
fn raw_audio_resumes_from_a_byte_cursor() {
    let primary = Mock::start(vec![audio(vec![AUDIO], None, false); 2]);
    let backup = Mock::start(vec![]);
    let mut service = start(&primary, &backup);
    for path in [SPEECH, TTS] {
        let (head, body) = http::read_message(&mut wire(service.port, "POST", path, CLIENT_KEY, &[], INPUT)).unwrap();
        assert_eq!((status(&head), body.as_slice()), (200, AUDIO));
        assert_eq!(header(&head, "content-type").as_deref(), Some("audio/wav"));
        assert_eq!(header(&head, "cache-control").as_deref(), Some("no-store"));
        assert_eq!(header(&head, "x-ck-stream-cursor").as_deref(), Some("v1.b.0"));
        let id = header(&head, "x-ck-stream-id").unwrap();
        assert_eq!(id.len(), 32);
        let initial = records(&service);
        assert_eq!(initial.len(), 1, "{initial:?}");
        assert_eq!(initial[0]["endpoint"], format!("POST {path}"));
        assert_eq!(initial[0]["target"], "first/grok-tts");
        assert_eq!(initial[0]["control_ref"], "demo");
        assert!(initial[0]["tokens"].get("total_tokens").is_none(), "{initial:?}");
        let get = |query: &str, key: &str, id: &str| {
            let path = format!("/v1/streams?after={query}");
            http::read_message(&mut wire(
                service.port,
                "GET",
                &path,
                key,
                &[("x-ck-stream-id", id)],
                "",
            ))
            .unwrap()
        };
        for n in [0, 3, AUDIO.len()] {
            let cursor = format!("v1.b.{n}");
            let (head, bytes) = get(&cursor, CLIENT_KEY, &id);
            assert_eq!((status(&head), bytes.as_slice()), (200, &AUDIO[n..]));
            assert_eq!(header(&head, "content-type").as_deref(), Some("audio/wav"));
            assert_eq!(header(&head, "x-ck-stream-cursor").as_deref(), Some(cursor.as_str()));
        }
        assert_eq!(status(&get("v1.e.1", CLIENT_KEY, &id).0), 400);
        assert_eq!(status(&get("v1.b.17", CLIENT_KEY, &id).0), 400);
        let (head, foreign) = get("invalid", UNINITIALIZED_KEY, &id);
        assert_eq!(status(&head), 410);
        for wrong in ["bad-id", "00000000000000000000000000000000"] {
            let (head, missing) = get("invalid", CLIENT_KEY, wrong);
            assert_eq!((status(&head), missing.as_slice()), (410, foreign.as_slice()));
        }
        assert!(records(&service).is_empty(), "replay published new usage");
    }
    let sent = primary.seen();
    assert_eq!(sent.len(), 2);
    for call in sent {
        assert_eq!(call.path, "/v1/tts");
        assert_eq!(call.auth.as_deref(), Some("Bearer speech-first"));
        assert_eq!(
            upstream_body(&call),
            json!({"text":"wave","voice_id":"ara","language":"en","output_format":{"codec":"wav","sample_rate":24000},"speed":1.25})
        );
    }
    assert!(backup.seen().is_empty());
    assert!(service.terminate().success());
    assert_eq!((service.remaining(), service.revision()), (100, 2));
}

#[test]
fn speech_commits_at_its_first_audio_byte() {
    use std::io::{BufRead, BufReader, Read};
    let primary = Mock::start(vec![audio(vec![], None, true)]);
    let backup = Mock::start(vec![audio(vec![AUDIO], Some(0), false)]);
    let service = start(&primary, &backup);
    let mut socket = wire(service.port, "POST", SPEECH, CLIENT_KEY, &[], INPUT);
    let until = std::time::Instant::now() + WAIT;
    while backup.seen().is_empty() && std::time::Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        backup.seen().len(),
        1,
        "failed to retry before any audio: {}",
        service.log()
    );
    socket.set_read_timeout(Some(Duration::from_millis(250))).unwrap();
    let head = socket.read(&mut [0]);
    backup.release();
    assert!(
        matches!(head, Err(ref e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
        "received a response before first audio byte: {head:?}"
    );
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let (head, bytes) = http::read_message(&mut socket).unwrap();
    assert_eq!((status(&head), bytes.as_slice()), (200, AUDIO));
    assert_eq!(header(&head, "content-type").as_deref(), Some("audio/wav"));
    assert_eq!(primary.seen().len(), 1);
    assert_eq!(
        primary.seen()[0].body,
        backup.seen()[0].body,
        "first attempt and rebuilt request differ"
    );

    let primary = Mock::start(vec![audio(vec![&AUDIO[..8], &AUDIO[8..]], Some(1), true)]);
    let backup = Mock::start(vec![]);
    let mut service = start(&primary, &backup);
    let mut socket = BufReader::new(wire(service.port, "POST", TTS, CLIENT_KEY, &[], INPUT));
    let mut head = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    assert_eq!(status(&head), 200);
    let mut first = String::new();
    socket.read_line(&mut first).unwrap();
    let n = usize::from_str_radix(first.trim(), 16).unwrap();
    let mut prefix = vec![0; n];
    socket.read_exact(&mut prefix).unwrap();
    primary.release();
    assert_eq!(prefix, AUDIO[..8]);
    let mut tail = Vec::new();
    socket.read_to_end(&mut tail).unwrap();
    assert!(
        http::dechunk(tail.strip_prefix(b"\r\n").unwrap()).is_none(),
        "truncated audio ended cleanly: {tail:?}"
    );
    assert!(backup.seen().is_empty(), "a committed request sent to backup");
    assert!(service.terminate().success());
    assert_eq!(service.remaining(), 100);
}

#[test]
fn speech_validation_and_native_options_match_baseline() {
    let primary = Mock::start(vec![audio(vec![AUDIO], None, false); 2]);
    let backup = Mock::start(vec![]);
    let service = start(&primary, &backup);
    let post = |body: &str| http::post_to(service.port, TTS, Some(CLIENT_KEY), &[], body);
    for (body, message) in [
        ("{", "body must be valid JSON"),
        (r#"{"input":"  "}"#, "input is required"),
        (
            r#"{"model":"xai/grok-4","input":"x"}"#,
            "Model xai/grok-4 is not supported on /v1/audio/speech. Use grok-tts.",
        ),
        (r#"{"input":"x","output_format":[]}"#, "output_format must be an object"),
        (
            r#"{"input":"x","response_format":"ogg"}"#,
            "response_format must be mp3, wav, or pcm",
        ),
        (r#"{"input":"x","speed":1e400}"#, "json: unsupported value: +Inf"),
        (
            &format!(r#"{{"input":"{}"}}"#, "界".repeat(60_001)),
            "input is longer than 60000 characters",
        ),
        (
            &format!(r#"{{"input":"{}"}}"#, "x".repeat(1 << 20)),
            "request body is larger than 1MB",
        ),
    ] {
        let reply = post(body);
        assert_eq!(reply.status, 400, "{}", reply.body);
        assert_eq!(reply.json()["error"]["message"], message);
    }
    assert_eq!(
        http::post_to(service.port, SPEECH, Some("invalid-creds"), &[], INPUT).status,
        401
    );
    let chat = service.post(
        CLIENT_KEY,
        r#"{"model":"grok-tts","messages":[{"role":"user","content":"x"}]}"#,
    );
    assert_eq!(chat.status, 400, "{}", chat.body);
    assert!(
        chat.body.contains("only supported on /v1/audio/speech and /v1/tts"),
        "{}",
        chat.body
    );
    assert!(primary.seen().is_empty());
    assert!(backup.seen().is_empty());
    for (body, expected) in [
        (
            r#"{"model":"xai/grok-voice-tts-1.0(high)","text":"native","voice_id":" Rex ","output_format":{"codec":"PCM","sample_rate":16000.9},"speed":0}"#,
            json!({"text":"native","voice_id":"rex","language":"auto","output_format":{"codec":"pcm","sample_rate":16000}}),
        ),
        (
            r#"{"input":"x","response_format":"mp3","output_format":{"codec":"wav"},"speed":3}"#,
            json!({"text":"x","voice_id":"eve","language":"auto","speed":3}),
        ),
    ] {
        assert_eq!(post(body).status, 200);
        assert_eq!(upstream_body(primary.seen().last().unwrap()), expected);
    }
}

#[test]
fn speech_empty_audio_fails_over_or_reports_empty_stream() {
    for (second, want) in [
        (audio(vec![AUDIO], None, false), 200),
        (audio(vec![], None, false), 500),
    ] {
        let primary = Mock::start(vec![audio(vec![], None, false)]);
        let backup = Mock::start(vec![second]);
        let service = start(&primary, &backup);
        let (head, body) = http::read_message(&mut wire(service.port, "POST", TTS, CLIENT_KEY, &[], INPUT)).unwrap();
        assert_eq!(status(&head), want, "{head}: {body:?}");
        if want == 200 {
            assert_eq!(body, AUDIO);
        } else {
            assert!(String::from_utf8_lossy(&body).contains("empty_stream"), "{body:?}");
            assert!(header(&head, "x-ck-stream-id").is_none());
        }
        assert_eq!((primary.seen().len(), backup.seen().len()), (1, 1));
    }
}
