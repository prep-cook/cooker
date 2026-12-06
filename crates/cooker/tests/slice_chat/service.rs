//! The `cooker` child process under test, its private directory and configuration.

use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

#[path = "../support/catalog_sources.rs"]
mod catalog_sources_test;

use super::http::{Response, post};
use super::mock::{Mock, Seen};
use super::{BIN, CLIENT_KEY, LEGACY_KEY, SAVE_GATE_ENV, UNINITIALIZED_KEY, UPSTREAM_KEY, WAIT};

pub static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

pub struct Service {
    pub root: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub gate: PathBuf,
    pub port: u16,
    configured_port: u16,
    pub child: Option<Child>,
    pub log: Arc<Mutex<String>>,
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

pub fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

impl Service {
    /// A private directory with the §4 configuration: control keys `demo` and `other` (never
    /// initialized), the legacy key, and one OpenAI-compatible upstream with alias `fast`.
    pub fn new(mock: &Mock) -> Service {
        Service::configured(
            true,
            &format!(
                "api-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: {}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: up-model\n          alias: fast\n",
                mock.base_url()
            ),
        )
    }

    /// The `server` section, then (with `access`) the slice-1 access and quota sections,
    /// then `tail` (upstreams, routing, load balancers). Without `access` the service is
    /// open: no key, no quota.
    pub fn configured(access: bool, tail: &str) -> Service {
        Service::with_config(|port, data| {
            let mut text = format!("server:\n  host: 127.0.0.1\n  port: {port}\n");
            if access {
                text.push_str(&format!(
                    "access:\n  api-keys: [{LEGACY_KEY}]\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\n    - ref: other\n      key: {UNINITIALIZED_KEY}\nquota:\n  directory: {}\n",
                    data.display()
                ));
            }
            text.push_str(tail);
            text
        })
    }

    /// A private directory whose configuration `render` writes from the listen port and the
    /// quota directory.
    pub fn with_config(render: impl FnOnce(u16, &Path) -> String) -> Service {
        Self::with_config_in(&std::env::temp_dir(), render)
    }

    pub fn with_config_in(directory: &Path, render: impl FnOnce(u16, &Path) -> String) -> Service {
        Self::with_config_at_port(directory, None, render)
    }

    /// Lets the child reserve its own port at bind time, including after a restart.
    #[allow(dead_code)] // used by model_router only
    pub fn with_ephemeral_port(render: impl FnOnce(u16, &Path) -> String) -> Service {
        Self::with_config_at_port(&std::env::temp_dir(), Some(0), render)
    }

    fn with_config_at_port(directory: &Path, port: Option<u16>, render: impl FnOnce(u16, &Path) -> String) -> Service {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let root = directory.join(format!("cooker-http-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        private_dir(&root);
        let data = root.join("data");
        private_dir(&data);
        // The stream pool opens under $XDG_RUNTIME_DIR/cooker; the test owns that directory
        // instead of borrowing the session's, which a container or CI runner may not set.
        private_dir(&root.join("runtime"));
        let port = port.unwrap_or_else(free_port);
        let config = root.join("config.yaml");
        std::fs::write(
            &config,
            render(port, &data) + &catalog_sources_test::embedded_catalog_sources(&root),
        )
        .unwrap();
        let gate = root.join("save-gate");
        Service {
            root,
            config,
            data,
            gate,
            port,
            configured_port: port,
            child: None,
            log: Arc::default(),
        }
    }

    pub fn quota_init(&self, tokens: u64) {
        self.quota_init_for("demo", tokens);
    }

    pub fn quota_init_for(&self, reference: &str, tokens: u64) {
        let mut child = Command::new(BIN)
            .args(["quota", "init", "--config"])
            .arg(&self.config)
            .args(["--ref", reference, "--tokens", &tokens.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Bounded: a command that does not exit fails the test instead of hanging the suite.
        let deadline = Instant::now() + WAIT;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
            }
            thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "`cooker quota init` failed with {}: {}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn start(&mut self) {
        assert!(self.child.is_none());
        let mut child = Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .env(SAVE_GATE_ENV, &self.gate)
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            // The process log directory (546ca49d `logging::resolve_log_dir`), never the cwd.
            .env("CK_WRITABLE_PATH", self.root.join("writable"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let bound_port =
            (self.configured_port == 0).then(|| watch_bound_port(child.stderr.take().unwrap(), self.log.clone()));
        for pipe in [
            child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
            child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let log = self.log.clone();
            thread::spawn(move || capture_pipe(pipe, &log, |_| {}));
        }
        if let Some(bound_port) = bound_port {
            self.child = Some(child);
            self.port = bound_port.recv_timeout(WAIT).unwrap_or_else(|error| {
                let child = self.child.as_mut().unwrap();
                let status = child.try_wait().unwrap();
                panic!(
                    "cooker child {} did not report its bound port: {error}; status {status:?}",
                    child.id()
                );
            });
            return;
        }
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                thread::sleep(Duration::from_millis(100));
                panic!("cooker exited with {status} before listening:\n{}", self.log());
            }
            if TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cooker did not listen on {}:\n{}",
                self.port,
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
        self.child = Some(child);
    }

    /// Starts `cooker --config` expecting it to refuse: returns its exit status and output,
    /// and fails if it listens or does not exit in time.
    #[allow(dead_code)] // used by `slice_route` only
    pub fn refused_start(&self) -> (ExitStatus, String) {
        let mut child = Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            // The process log directory (546ca49d `logging::resolve_log_dir`), never the cwd.
            .env("CK_WRITABLE_PATH", self.root.join("writable"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if (self.configured_port != 0 && TcpStream::connect(("127.0.0.1", self.port)).is_ok())
                || Instant::now() >= deadline
            {
                let _ = child.kill();
                let out = child.wait_with_output().unwrap();
                panic!(
                    "cooker started instead of refusing the configuration:\n{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            thread::sleep(Duration::from_millis(20));
        };
        let out = child.wait_with_output().unwrap();
        assert!(
            !String::from_utf8_lossy(&out.stderr)
                .lines()
                .any(|line| bound_port(line).is_some()),
            "refused cooker child announced a bound listener"
        );
        if self.configured_port != 0 {
            assert!(
                TcpStream::connect(("127.0.0.1", self.port)).is_err(),
                "nothing listens after a refused start"
            );
        }
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (status, strip_ansi(&text))
    }

    pub fn running(&mut self) -> bool {
        self.child.as_mut().is_some_and(|c| c.try_wait().unwrap().is_none())
    }

    /// SIGTERM and wait for the exit.
    pub fn terminate(&mut self) -> ExitStatus {
        self.send_term();
        self.wait_exit(WAIT)
    }

    pub fn send_term(&mut self) {
        let pid = self.child.as_ref().expect("running").id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    }

    pub fn wait_exit(&mut self, limit: Duration) -> ExitStatus {
        let deadline = Instant::now() + limit;
        let child = self.child.as_mut().expect("running");
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                self.child = None;
                return status;
            }
            assert!(Instant::now() < deadline, "cooker did not exit:\n{}", self.log());
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// SIGKILL: no graceful shutdown runs.
    pub fn crash(&mut self) {
        let mut child = self.child.take().expect("running");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    pub fn post(&self, key: &str, body: &str) -> Response {
        post(self.port, Some(key), body)
    }

    pub fn block_saves(&self) {
        std::fs::write(&self.gate, b"").unwrap();
    }

    pub fn allow_saves(&self) {
        let _ = std::fs::remove_file(&self.gate);
    }

    pub fn quota(&self) -> Value {
        let text = std::fs::read_to_string(self.data.join("quota.json")).expect("quota.json");
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }

    pub fn remaining(&self) -> u64 {
        self.quota()["records"]["demo"]["remaining"]
            .as_u64()
            .expect("demo record")
    }

    pub fn revision(&self) -> u64 {
        self.quota()["revision"].as_u64().expect("revision")
    }

    /// Waits until quota.json holds `remaining` for `demo`.
    pub fn wait_remaining(&self, remaining: u64) {
        let deadline = Instant::now() + WAIT;
        while std::fs::read_to_string(self.data.join("quota.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["records"]["demo"]["remaining"].as_u64())
            != Some(remaining)
        {
            assert!(
                Instant::now() < deadline,
                "remaining never became {remaining}:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Probes admission without charging: an invalid body is a local 400 once admitted, and
    /// a refusal (429/403/503) otherwise.
    pub fn probe(&self) -> u16 {
        self.post(CLIENT_KEY, "{").status
    }

    pub fn wait_probe(&self, status: u16, limit: Duration) {
        let deadline = Instant::now() + limit;
        while self.probe() != status {
            assert!(
                Instant::now() < deadline,
                "admission probe never returned {status}:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn log(&self) -> String {
        strip_ansi(&self.log.lock().unwrap())
    }

    /// Request log lines for one control-key record.
    pub fn lines(&self, record: &str) -> Vec<String> {
        let needle = format!("ref={record}");
        self.log()
            .lines()
            .filter(|l| l.contains(&needle))
            .map(str::to_owned)
            .collect()
    }

    pub fn wait_lines(&self, record: &str, count: usize) -> Vec<String> {
        self.wait_lines_within(record, count, WAIT)
    }

    pub fn wait_lines_within(&self, record: &str, count: usize, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let lines = self.lines(record);
            if lines.len() >= count {
                return lines;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} log lines for {record}:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn make_data_read_only(&self, read_only: bool) {
        let mode = if read_only { 0o500 } else { 0o700 };
        std::fs::set_permissions(&self.data, std::fs::Permissions::from_mode(mode)).unwrap();
        if read_only {
            // A privileged runner ignores the mode, so the failure could not be simulated.
            let probe = self.data.join(".probe");
            assert!(
                std::fs::write(&probe, b"").is_err(),
                "the test runner can write a 0500 directory"
            );
        }
    }
}

fn capture_pipe(pipe: impl Read, log: &Mutex<String>, mut on_line: impl FnMut(&str)) {
    let mut pipe = BufReader::new(pipe);
    let mut buf = Vec::new();
    // Keep each pipe's unfinished line private, including an unterminated tail at EOF.
    while let Ok(1..) = pipe.read_until(b'\n', &mut buf) {
        if !buf.ends_with(b"\n") {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        on_line(&line);
        log.lock().unwrap().push_str(&line);
        buf.clear();
    }
}

fn bound_port(line: &str) -> Option<u16> {
    line.trim_end()
        .strip_prefix("cooker: listening on 127.0.0.1:")?
        .parse()
        .ok()
        .filter(|&port| port != 0)
}

// The bound address comes from this child's stderr, not a possibly unrelated TCP listener.
fn watch_bound_port(stderr: ChildStderr, log: Arc<Mutex<String>>) -> Receiver<u16> {
    let (sender, receive) = mpsc::channel();
    thread::spawn(move || {
        capture_pipe(stderr, &log, |line| {
            if let Some(port) = bound_port(line) {
                let _ = sender.send(port);
            }
        });
    });
    receive
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::set_permissions(&self.data, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The value of `name=value` in a log line.
pub fn field(line: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&prefix))
        .map(|v| v.trim_matches(|c| c == '"' || c == ',').to_owned())
}

pub fn number(line: &str, name: &str) -> u64 {
    field(line, name)
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in {line}"))
}

/// A service with `demo` initialized to `tokens` and running.
pub fn running(mock: &Mock, tokens: u64) -> Service {
    let mut service = Service::new(mock);
    service.quota_init(tokens);
    service.start();
    service
}

pub fn upstream_body(seen: &Seen) -> Value {
    serde_json::from_str(&seen.body).unwrap_or_else(|e| panic!("{e}: {}", seen.body))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FragmentReader {
        fragments: Receiver<&'static [u8]>,
        ready: mpsc::Sender<()>,
    }

    impl Read for FragmentReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.ready.send(());
            let Ok(fragment) = self.fragments.recv() else {
                return Ok(0);
            };
            buf[..fragment.len()].copy_from_slice(fragment);
            Ok(fragment.len())
        }
    }

    #[test]
    fn capture_pipe_keeps_request_lines_complete_and_separate() {
        let service = Service::with_ephemeral_port(|_, _| String::new());
        let (while_partial, after_unrelated, after_complete) = thread::scope(|scope| {
            let start_pipe = || {
                let (send, fragments) = mpsc::channel();
                let (ready, next_read) = mpsc::channel();
                let log = service.log.clone();
                scope.spawn(move || capture_pipe(FragmentReader { fragments, ready }, &log, |_| {}));
                next_read.recv().unwrap();
                // The next read starts only after the previous fragment has been processed.
                move |fragment: &'static [u8]| {
                    send.send(fragment).unwrap();
                    next_read.recv().unwrap();
                }
            };
            let stdout = start_pipe();
            let stderr = start_pipe();
            stdout(b"INFO request ref=demo request_id=0");
            let while_partial = service.lines("demo");
            stderr(b"WARN unrelated ");
            stderr(b"diagnostic\n");
            let after_unrelated = service.lines("demo");
            stdout(b"123 attempt=1\n");
            let after_complete = service.lines("demo");
            stderr(b"INFO request ref=demo request_id=");
            (while_partial, after_unrelated, after_complete)
        });
        let request = "INFO request ref=demo request_id=0123 attempt=1";
        assert_eq!(
            (while_partial, after_unrelated, after_complete, service.log()),
            (
                vec![],
                vec![],
                vec![request.to_owned()],
                format!("WARN unrelated diagnostic\n{request}\n")
            )
        );
    }
}
