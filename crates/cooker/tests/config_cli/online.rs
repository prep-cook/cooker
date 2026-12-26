use super::*;
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

const REV: &str = "GET /admin/v0/config/revisions?limit=1 HTTP/1.1";
const IMPORT: &str = "POST /admin/v0/config/import HTTP/1.1";
const KEY: &str = "fixture-online-manager";
const ENV_KEY: &str = "fixture-environment-manager";
const AUTH: &str = "Bearer fixture-online-manager";

struct Seen {
    line: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

fn read_request(stream: &mut TcpStream) -> Seen {
    stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut headers = BTreeMap::new();
    loop {
        let mut header = String::new();
        assert_ne!(reader.read_line(&mut header).unwrap(), 0);
        if header == "\r\n" {
            break;
        }
        let (name, value) = header.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let len = headers.get("content-length").map_or(0, |len| len.parse().unwrap());
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    Seen {
        line: line.trim_end().to_owned(),
        headers,
        body,
    }
}

struct Mock {
    listener: TcpListener,
    worker: thread::JoinHandle<Vec<Seen>>,
}

impl Mock {
    fn finish(self) -> Vec<Seen> {
        let seen = self.worker.join().unwrap();
        match self.listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => seen,
            _ => panic!("unexpected extra management request"),
        }
    }
}

fn mock(steps: impl FnOnce(u16) -> Vec<(u16, Option<String>, &'static str)>) -> (u16, Mock) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let steps = steps(port);
    listener.set_nonblocking(true).unwrap();
    let connections = listener.try_clone().unwrap();
    let worker = thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, location, body) in steps {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match connections.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("waiting for mock connection: {e}"),
                }
            };
            seen.push(read_request(&mut stream));
            write!(stream, "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n", body.len()).unwrap();
            if let Some(location) = location {
                write!(stream, "Location: {location}\r\n").unwrap();
            }
            write!(stream, "\r\n{body}").unwrap();
        }
        seen
    });
    (port, Mock { listener, worker })
}

const SOURCE: &str = "server: {port: 8318}\n";

fn write_source(root: &Path) {
    std::fs::write(root.join("source.yaml"), SOURCE).unwrap();
}

fn assert_no_local_store(root: &Path) {
    let files: std::collections::BTreeSet<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files, ["source.yaml".to_owned()].into());
}

fn remote(root: &Path, base: &str) -> Command {
    let mut command = cooker(root);
    command.args([
        "--management-base-url",
        base,
        "config",
        "import",
        "source.yaml",
        "--db",
        "must-not-open.db",
    ]);
    command
}

#[test]
fn explicit_online_import_sends_the_file_and_exact_destination_revision() {
    let (port, server) = mock(|_| {
        vec![
            (200, None, r#"{"revisions":[{"rev":17}]}"#),
            (200, None, r#"{"revision":18}"#),
        ]
    });
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    write_source(dir.path());
    let output = remote(dir.path(), &format!("  127.0.0.1:{port}///  "))
        .env("CK_MANAGEMENT_KEY", ENV_KEY)
        .args(["--password", KEY])
        .output()
        .unwrap();
    assert_eq!(success(output), b"Imported revision 18 through the management API\n");
    let seen = server.finish();
    assert_eq!(seen[0].line, REV);
    assert_eq!(seen[1].line, IMPORT);
    assert!(seen.iter().all(|req| req.header("authorization") == Some(AUTH)));
    assert_eq!(seen[0].header("if-match"), None);
    assert_eq!(seen[1].header("if-match"), Some("\"17\""));
    assert_eq!(seen[1].header("content-type"), Some("application/yaml"));
    let sent = ck_config::Config::parse(std::str::from_utf8(&seen[1].body).unwrap()).unwrap();
    assert_eq!(sent.port, 8318);
    assert_no_local_store(dir.path());
}

#[test]
fn online_denial_and_stale_receipt_never_change_local_state_or_echo_secrets() {
    let denied = r#"{"error":"fixture-environment-manager"}"#;
    for (status, steps, reason) in [
        (401, vec![(401, None, denied)], "management revisions: HTTP 401"),
        (
            412,
            vec![(200, None, r#"{"revisions":[]}"#), (412, None, denied)],
            "management import: HTTP 412",
        ),
    ] {
        let (port, server) = mock(|_| steps);
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        write_source(dir.path());
        let output = remote(
            dir.path(),
            &format!("http://fixture-user:fixture-url-secret@127.0.0.1:{port}"),
        )
        .env("CK_MANAGEMENT_KEY", ENV_KEY)
        .output()
        .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.stdout.is_empty());
        assert!(!stderr.contains(ENV_KEY) && !stderr.contains("fixture-url-secret"));
        refuses(output, reason);
        let seen = server.finish();
        assert_eq!(seen[0].line, REV);
        assert!(
            seen.iter()
                .all(|req| req.header("authorization") == Some("Bearer fixture-environment-manager"))
        );
        if status == 412 {
            assert_eq!(seen[1].line, IMPORT);
            assert_eq!(seen[1].header("if-match"), Some("\"0\""));
        }
        assert_no_local_store(dir.path());
    }
}

#[test]
fn a_refused_import_says_why_and_where_and_nothing_else_of_the_answer() {
    for (body, shown) in [
        (
            r#"{"errors":[{"detail":"the server cannot use the value at the pointer","resource":"setting/routing","pointer":"/strategy","title":"fixture-unprinted"}]}"#,
            "management import: HTTP 400: the server cannot use the value at the pointer (setting/routing /strategy)",
        ),
        (
            r#"{"errors":[{"detail":"send the secrets again","pointers":["/keys/0/api-key","/keys/1/api-key"]}]}"#,
            "management import: HTTP 400: send the secrets again (/keys/0/api-key /keys/1/api-key)",
        ),
        (
            r#"{"errors":[{"detail":"unknown key fixture-online-manager"}]}"#,
            "management import: HTTP 400",
        ),
    ] {
        let (port, server) = mock(|_| vec![(200, None, r#"{"revisions":[]}"#), (400, None, body)]);
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        write_source(dir.path());
        let output = remote(dir.path(), &format!("http://127.0.0.1:{port}"))
            .env("CK_MANAGEMENT_KEY", KEY)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(KEY) && !stderr.contains("fixture-unprinted"),
            "{stderr}"
        );
        refuses(output, shown);
        assert_eq!(server.finish()[1].line, IMPORT);
        assert_no_local_store(dir.path());
    }
}

#[test]
fn both_revision_read_and_import_refuse_redirects() {
    for during_import in [false, true] {
        let (other, unselected) = mock(|_| vec![]);
        let (port, server) = mock(|_| {
            let mut steps = Vec::new();
            if during_import {
                steps.push((200, None, r#"{"revisions":[{"rev":2}]}"#));
            }
            steps.push((307, Some(format!("http://127.0.0.1:{other}/wrong-owner")), ""));
            steps
        });
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        write_source(dir.path());
        let output = remote(dir.path(), &format!("http://127.0.0.1:{port}"))
            .env("CK_MANAGEMENT_KEY", KEY)
            .output()
            .unwrap();
        assert!(unselected.finish().is_empty());
        assert!(output.stdout.is_empty());
        refuses(output, "must use the final management URL without redirects");
        let seen = server.finish();
        assert_eq!(seen[0].line, REV);
        assert_eq!(seen[0].header("authorization"), Some(AUTH));
        if during_import {
            assert_eq!(seen[1].line, IMPORT);
            assert_eq!(seen[1].header("authorization"), Some(AUTH));
        }
        assert_no_local_store(dir.path());
    }
}

#[test]
fn an_explicit_blank_destination_is_not_an_offline_import() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    write_source(dir.path());
    for invalid in ["", "   "] {
        refuses(remote(dir.path(), invalid).output().unwrap(), "invalid management URL");
        assert_no_local_store(dir.path());
    }
}

#[test]
fn anonymous_noninteractive_import_needs_an_accepted_revision_receipt() {
    let (port, server) = mock(|_| vec![(200, None, r#"{"revisions":[]}"#), (202, None, r#"{"queued":true}"#)]);
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    write_source(dir.path());
    let output = remote(dir.path(), &format!("http://127.0.0.1:{port}"))
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    refuses(output, "configuration import response has no revision");
    assert!(server.finish().iter().all(|req| req.header("authorization").is_none()));
    assert_no_local_store(dir.path());
}
