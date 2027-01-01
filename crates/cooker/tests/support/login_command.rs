//! The login commands run as processes, and the browser's answer to them.

use std::io::{Read, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

/// The longest a command may take from its start.
pub const LIMIT: Duration = Duration::from_secs(15);

/// A loopback port nothing listens on.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The command in `dir`, with `proxy` as `requests.proxy-url`; the environment's proxies are
/// dead.
pub fn command(dir: &Path, args: &[&str], proxy: &str) -> Command {
    let dead = format!("http://127.0.0.1:{}", free_port());
    std::fs::write(
        dir.join("config.yaml"),
        format!("config-version: 8\nserver:\n  port: 0\nrequests:\n  proxy-url: {proxy}\n"),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cooker"));
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("HTTP_PROXY", &dead)
        .env("HTTPS_PROXY", &dead)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A piece of output, `true` for one of stderr.
type Piece = (bool, Vec<u8>);

fn forward(mut pipe: impl Read + Send + 'static, stderr: bool, to: Sender<Piece>) {
    std::thread::spawn(move || {
        let mut piece = [0; 4096];
        while let Ok(read @ 1..) = pipe.read(&mut piece) {
            if to.send((stderr, piece[..read].to_vec())).is_err() {
                break;
            }
        }
    });
}

/// A started command. Each wait on it ends [`LIMIT`] after its start: then it is killed, and
/// the failure shows what it printed.
pub struct Running {
    child: Child,
    deadline: Instant,
    arriving: Receiver<Piece>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Running {
    pub fn start(mut command: Command) -> Self {
        let deadline = Instant::now() + LIMIT;
        let mut child = command.spawn().unwrap();
        let (to, arriving) = channel();
        forward(child.stdout.take().unwrap(), false, to.clone());
        forward(child.stderr.take().unwrap(), true, to);
        Self {
            child,
            deadline,
            arriving,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn keep(&mut self, (stderr, piece): Piece) {
        let kept = if stderr { &mut self.stderr } else { &mut self.stdout };
        kept.extend(piece);
    }

    /// Waits for more output; false once the command has closed both pipes.
    fn more(&mut self) -> bool {
        match self.arriving.recv_timeout(self.left()) {
            Ok(piece) => self.keep(piece),
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => self.fail("the command ran past its limit"),
        }
        true
    }

    fn fail(&mut self, why: &str) -> ! {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The kill closes the pipes; take what was still on the way.
        while let Ok(piece) = self.arriving.recv_timeout(Duration::from_secs(1)) {
            self.keep(piece);
        }
        let stdout = String::from_utf8_lossy(&self.stdout);
        let stderr = String::from_utf8_lossy(&self.stderr);
        panic!("{why}\nstdout: {stdout}\nstderr: {stderr}");
    }

    /// The sign-in page it prints, the first line that names a `state`; none once it has
    /// ended without one.
    pub fn page(&mut self) -> Option<url::Url> {
        loop {
            let printed = String::from_utf8_lossy(&self.stdout);
            let whole = printed.rsplit_once('\n').map_or("", |(lines, _)| lines);
            if let Some(line) = whole.lines().find(|line| line.contains("state=")) {
                return Some(url::Url::parse(line.trim()).unwrap());
            }
            if !self.more() {
                return None;
            }
        }
    }

    /// Types `line` and closes the input.
    pub fn say(&mut self, line: &[u8]) {
        self.child.stdin.take().unwrap().write_all(line).unwrap();
    }

    /// The browser's return to the command's callback listener.
    pub fn call_back(&mut self, port: u16, target: &str) {
        let mut callback = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => break stream,
                Err(_) if !self.left().is_zero() && self.child.try_wait().unwrap().is_none() => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => self.fail(&format!("no callback listener: {error}")),
            }
        };
        let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        callback.write_all(request.as_bytes()).unwrap();
        let wait = self.left().max(Duration::from_millis(1));
        callback.set_read_timeout(Some(wait)).unwrap();
        let _ = callback.read_to_end(&mut Vec::new());
    }

    /// Its exit status and everything it printed.
    pub fn finish(mut self) -> Output {
        drop(self.child.stdin.take());
        while self.more() {}
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                let stdout = std::mem::take(&mut self.stdout);
                let stderr = std::mem::take(&mut self.stderr);
                return Output { status, stdout, stderr };
            }
            if self.left().is_zero() {
                self.fail("the command did not exit");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts a browser login on a free callback port and waits for its sign-in page. The command
/// cannot be asked for any free port, and it binds the one it is given before it prints the
/// page: one that ends without a page may have lost the port, so another port is tried.
pub fn browser_login_on_a_port(command: impl Fn(u16) -> Command) -> (Running, u16, url::Url) {
    let mut attempts = 3;
    loop {
        let port = free_port();
        let mut running = Running::start(command(port));
        if let Some(page) = running.page() {
            return (running, port, page);
        }
        attempts -= 1;
        if attempts == 0 {
            running.fail("the command printed no sign-in page");
        }
    }
}

/// The value of `name` in the query of a sign-in page.
pub fn in_query(page: &url::Url, name: &str) -> Option<String> {
    let value = page.query_pairs().find(|(key, _)| key == name);
    value.map(|(_, value)| value.into_owned())
}
