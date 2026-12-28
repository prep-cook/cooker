//! The `cooker` child process under test, its private directory and configuration.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ck_server::store::config_store::ConfigStore;

#[path = "../support/catalog_sources.rs"]
mod catalog_sources_test;

use super::http::{Response, post};
use super::mock::{Mock, Seen};
use super::{BIN, CLIENT_KEY, LEGACY_KEY, OTHER_KEY, SAVE_GATE_ENV, UPSTREAM_KEY, WAIT};

pub static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

pub struct Service {
    pub root: PathBuf,
    pub config: PathBuf,
    pub gate: PathBuf,
    /// The port the running child announced; 0 before the first start.
    pub port: u16,
    pub child: Option<Child>,
    pub log: Arc<Mutex<String>>,
    /// The milliseconds responses in progress get after SIGTERM, instead of 30 s. Debug
    /// builds only.
    pub drain_limit: Option<u64>,
}

pub fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Whether the process holds a listening TCP socket, announced or not.
fn listens(pid: u32) -> bool {
    let table = ["tcp", "tcp6"].map(|name| std::fs::read_to_string(format!("/proc/{pid}/net/{name}")));
    let listening: Vec<String> = table
        .iter()
        .flatten()
        .flat_map(|table| table.lines().skip(1))
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|fields| fields[3] == "0A")
        .map(|fields| format!("socket:[{}]", fields[9]))
        .collect();
    std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
        fds.flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .any(|target| listening.iter().any(|socket| target.as_os_str() == socket.as_str()))
    })
}

impl Service {
    /// A private directory with the test configuration: three client keys without a limit, and
    /// one OpenAI-compatible upstream with alias `fast`.
    pub fn new(mock: &Mock) -> Service {
        Service::configured(
            true,
            &format!(
                "api-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: {}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: up-model\n          alias: fast\n",
                mock.base_url()
            ),
        )
    }

    /// The `server` section, then (with `access`) the client keys, then `tail` (upstreams,
    /// routing, load balancers). Without `access` the service is open.
    pub fn configured(access: bool, tail: &str) -> Service {
        Service::with_config(|port| {
            let mut text = format!("server:\n  host: 127.0.0.1\n  port: {port}\n");
            if access {
                text.push_str(&format!(
                    "access:\n  api-keys: [{LEGACY_KEY}, {CLIENT_KEY}, {OTHER_KEY}]\n"
                ));
            }
            text.push_str(tail);
            text
        })
    }

    /// A private directory whose configuration `render` writes from the listen port.
    /// The port is 0: the child picks its own when it binds, so no other
    /// listener can take it in between.
    pub fn with_config(render: impl FnOnce(u16) -> String) -> Service {
        Self::with_config_in(&std::env::temp_dir(), render)
    }

    pub fn with_config_in(directory: &Path, render: impl FnOnce(u16) -> String) -> Service {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let root = directory.join(format!("cooker-http-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        private_dir(&root);
        // The stream pool opens under $XDG_RUNTIME_DIR/cooker; the test owns that directory
        // instead of borrowing the session's, which a container or CI runner may not set.
        private_dir(&root.join("runtime"));
        let config = root.join("config.yaml");
        std::fs::write(
            &config,
            render(0) + &catalog_sources_test::embedded_catalog_sources(&root),
        )
        .unwrap();
        let gate = root.join("save-gate");
        Service {
            root,
            config,
            gate,
            port: 0,
            child: None,
            log: Arc::default(),
            drain_limit: None,
        }
    }

    /// Gives the client key `key` a limit of `tokens` that never resets, before the first start.
    /// 0 stands for a limit already reached.
    pub fn limit(&self, key: &str, tokens: u64) {
        if tokens == 0 {
            self.limit(key, 1);
            let import = cooker::FirstImport::Required;
            let (store, _) = cooker::load_config(&self.root.join("cooker.db"), &self.config, import).unwrap();
            let record = ck_quota::Record {
                generation: 1,
                unit: ck_quota::Unit::Tokens,
                used: 1,
                reset: ck_quota::Reset::Never,
                since: None,
            };
            ck_quota::Store::save(&*store, &[(self.client_key(key).id, record)].into()).unwrap();
            return;
        }
        let mut config: serde_json::Value = serde_yaml_ng::from_str(&self.config_text()).unwrap();
        let keys = config["access"]["api-keys"].as_array_mut().unwrap();
        let entry = keys.iter_mut().find(|entry| **entry == *key).expect("a client key");
        *entry = serde_json::json!({"key": key, "limit": {"tokens": tokens, "reset": "never"}});
        std::fs::write(&self.config, serde_yaml_ng::to_string(&config).unwrap()).unwrap();
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(&self.config).unwrap()
    }

    fn client_key(&self, key: &str) -> ck_config::ClientKey {
        // A test may remove the file once it is imported.
        let config = match self.config.exists() {
            true => ck_config::Config::parse(&self.config_text()).unwrap(),
            false => self.published().load().unwrap().config,
        };
        (config.client_keys.into_iter().find(|entry| entry.key == key)).expect("a client key")
    }

    pub fn start(&mut self) {
        assert!(self.child.is_none());
        let mut child = Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .env(SAVE_GATE_ENV, &self.gate)
            .envs(
                self.drain_limit
                    .map(|limit| ("COOKER_TEST_DRAIN_LIMIT_MS", limit.to_string())),
            )
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            // The process log directory (`logging::resolve_log_dir`), never the cwd.
            .env("CK_WRITABLE_PATH", self.root.join("writable"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let bound_port = watch_bound_port(child.stderr.take().unwrap(), self.log.clone());
        let stdout = child.stdout.take().unwrap();
        let log = self.log.clone();
        thread::spawn(move || capture_pipe(stdout, &log, |_| {}));
        self.child = Some(child);
        self.port = bound_port.recv_timeout(WAIT).unwrap_or_else(|error| {
            let child = self.child.as_mut().unwrap();
            let status = child.try_wait().unwrap();
            panic!(
                "cooker child {} did not report its bound port: {error}; status {status:?}:\n{}",
                child.id(),
                self.log()
            );
        });
    }

    /// Starts `cooker --config` expecting it to refuse: returns its exit status and output,
    /// and fails if it listens or does not exit in time.
    #[allow(dead_code)] // used by `slice_route` only
    pub fn refused_start(&self) -> (ExitStatus, String) {
        let mut child = Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            // The process log directory (`logging::resolve_log_dir`), never the cwd.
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
            if listens(child.id()) || Instant::now() >= deadline {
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

    fn published(&self) -> ConfigStore {
        ConfigStore::open_published(&self.root.join("cooker.db")).unwrap()
    }

    /// What the published database says the client key `key` used.
    pub fn used(&self, key: &str) -> u64 {
        let image = ck_quota::Store::load(&self.published()).unwrap();
        image.get(&self.client_key(key).id).map_or(0, |record| record.used)
    }

    /// The limit of `key` less what it used.
    pub fn remaining_of(&self, key: &str) -> u64 {
        let limit = self.client_key(key).limit.expect("a limit");
        let ck_config::LimitAmount::Tokens(tokens) = limit.amount else {
            panic!("expected a token limit")
        };
        tokens.saturating_sub(self.used(key))
    }

    pub fn remaining(&self) -> u64 {
        self.remaining_of(CLIENT_KEY)
    }

    /// How many charges the process logged, since each one is a revision of the counts.
    pub fn revision(&self) -> u64 {
        let log = self.log();
        let revisions = log.split("live_revision=").skip(1);
        (revisions
            .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
            .max())
        .unwrap_or(0)
    }

    /// Waits until the published database leaves `remaining` to [`CLIENT_KEY`].
    pub fn wait_remaining(&self, remaining: u64) {
        let deadline = Instant::now() + WAIT;
        while self.remaining() != remaining {
            assert!(
                Instant::now() < deadline,
                "remaining never became {remaining}:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Probes admission without charging: an invalid body is a local 400 once admitted, and
    /// a refusal (429/503) otherwise.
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

    /// Request log lines of the client key [`CLIENT_KEY`], here `demo`, and any text after it.
    pub fn lines(&self, record: &str) -> Vec<String> {
        let record = record.replacen("demo", &self.client_key(CLIENT_KEY).id, 1);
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

    /// Whether the database can be published: its directory is this one.
    pub fn make_root_read_only(&self, read_only: bool) {
        let mode = if read_only { 0o500 } else { 0o700 };
        std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(mode)).unwrap();
        if read_only {
            // A privileged runner ignores the mode, so the failure could not be simulated.
            let probe = self.root.join(".probe");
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
        let _ = std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700));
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

/// A running service with a limit of `tokens` on [`CLIENT_KEY`].
pub fn running(mock: &Mock, tokens: u64) -> Service {
    let mut service = Service::new(mock);
    service.limit(CLIENT_KEY, tokens);
    service.start();
    service
}

pub fn upstream_body(seen: &Seen) -> serde_json::Value {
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
    fn an_unannounced_listener_is_seen() {
        let _listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(listens(std::process::id()));
    }

    #[test]
    fn capture_pipe_keeps_request_lines_complete_and_separate() {
        let service = Service::with_config(|_| format!("access: {{api-keys: [{CLIENT_KEY}]}}\n"));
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
            stdout(b"INFO request ref=key-1 request_id=0");
            let while_partial = service.lines("demo");
            stderr(b"WARN unrelated ");
            stderr(b"diagnostic\n");
            let after_unrelated = service.lines("demo");
            stdout(b"123 attempt=1\n");
            let after_complete = service.lines("demo");
            stderr(b"INFO request ref=key-1 request_id=");
            (while_partial, after_unrelated, after_complete)
        });
        let request = "INFO request ref=key-1 request_id=0123 attempt=1";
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
