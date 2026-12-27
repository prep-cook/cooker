//! A login or import command that stores nothing exits non-zero and says why on stderr.
//! Every failure is made locally: a missing file, a held callback port, a refused
//! callback, a proxy nothing listens on, or a loopback proxy that refuses.
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

#[path = "support/sign_in_state.rs"]
mod sign_in_state;
use sign_in_state::sign_in_state;

const LIMIT: Duration = Duration::from_secs(60);

/// A loopback port nothing listens on.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn spawn(dir: &std::path::Path, args: &[&str]) -> Child {
    spawn_through(dir, args, &format!("http://127.0.0.1:{}", free_port()))
}

/// The command with `proxy` as `requests.proxy-url`; the environment's proxies are dead.
fn spawn_through(dir: &std::path::Path, args: &[&str], proxy: &str) -> Child {
    let dead = format!("http://127.0.0.1:{}", free_port());
    std::fs::write(
        dir.join("config.yaml"),
        format!("config-version: 8\nserver:\n  port: 0\nrequests:\n  proxy-url: {proxy}\n"),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("HTTP_PROXY", &dead)
        .env("HTTPS_PROXY", &dead)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + LIMIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the command did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn assert_failed(output: &Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains(message), "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("authentication successful"), "{stdout}");
}

fn fails(args: &[&str], message: &str) {
    let temp = tempfile::tempdir().unwrap();
    let mut child = spawn(temp.path(), args);
    drop(child.stdin.take());
    assert_failed(&finish(child), message);
}

/// The command's callback port is already held, on every address.
fn fails_on_a_held_port(flag: &str, message: &str) {
    let held = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = held.local_addr().unwrap().port().to_string();
    fails(&[flag, "--no-browser", "--oauth-callback-port", &port], message);
}

#[test]
fn vertex_import() {
    fails(&["--vertex-import", "missing-key.json"], "missing-key.json");
}

#[test]
fn siwc_bind() {
    fails(&["--siwc-bind", "missing.json", "--no-browser"], "Sign in with ChatGPT");
}

#[test]
fn antigravity_login() {
    fails_on_a_held_port("--antigravity-login", "Antigravity authentication failed");
}

#[test]
fn codex_login() {
    fails_on_a_held_port("--codex-login", "Codex authentication failed");
}

#[test]
fn codex_device_login() {
    fails(&["--codex-device-login", "--no-browser"], "Codex authentication failed");
}

/// A busy port is exit 13, so the other failure is a callback that refuses the login.
#[test]
fn claude_login() {
    let temp = tempfile::tempdir().unwrap();
    let port = free_port();
    let text = port.to_string();
    let mut child = spawn(
        temp.path(),
        &["--claude-login", "--no-browser", "--oauth-callback-port", &text],
    );
    let (state, _) = sign_in_state(&mut child);
    call_back(
        &mut child,
        port,
        &format!("/callback?error=access_denied&state={state}"),
    );
    assert_failed(&finish(child), "Claude authentication failed");
}

/// The browser's return to the command's callback listener.
fn call_back(child: &mut Child, port: u16, target: &str) {
    let deadline = Instant::now() + LIMIT;
    let mut callback = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline && child.try_wait().unwrap().is_none() => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                panic!("no callback listener: {error}");
            }
        }
    };
    let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    callback.write_all(request.as_bytes()).unwrap();
    callback.set_read_timeout(Some(LIMIT)).unwrap();
    let _ = callback.read_to_end(&mut Vec::new());
}

/// A loopback proxy that records each request line and refuses the request.
fn recording_proxy() -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen, lines) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = seen.send(line);
        }
    });
    (url, lines)
}

// The Claude login has no such test: without the proxy its transport dials the provider
// itself. `ck-provider` checks the client it builds instead.
#[test]
fn codex_logins_use_the_configured_proxy() {
    let (proxy, seen) = recording_proxy();
    let connect = "CONNECT auth.openai.com:443 HTTP/1.1\r\n";

    let temp = tempfile::tempdir().unwrap();
    let child = spawn_through(temp.path(), &["--codex-device-login", "--no-browser"], &proxy);
    assert_failed(&finish(child), "Codex authentication failed");
    assert_eq!(seen.recv_timeout(LIMIT).unwrap(), connect);

    let temp = tempfile::tempdir().unwrap();
    let port = free_port();
    let args = [
        "--codex-login",
        "--no-browser",
        "--oauth-callback-port",
        &port.to_string(),
    ];
    let mut child = spawn_through(temp.path(), &args, &proxy);
    let (state, _) = sign_in_state(&mut child);
    call_back(&mut child, port, &format!("/auth/callback?code=fake&state={state}"));
    assert_failed(&finish(child), "Codex authentication failed");
    assert_eq!(seen.recv_timeout(LIMIT).unwrap(), connect);
}

#[test]
fn kimi_login() {
    fails(&["--kimi-login", "--no-browser"], "Kimi authentication failed");
}

#[test]
fn kimi_ai_login() {
    fails(&["--kimi-ai-login", "--no-browser"], "Kimi.ai authentication failed");
}

#[test]
fn xai_login() {
    fails(&["--xai-login", "--no-browser"], "xAI authentication failed");
}

#[test]
fn devin_login() {
    fails(&["--devin-login", "--no-browser"], "Devin sign-in canceled: no input");
}

#[test]
fn meta_login() {
    fails(&["--meta-login", "--no-browser"], "Meta authentication failed");
}

#[test]
fn copilot_login() {
    fails(
        &["--copilot-login", "--no-browser"],
        "GitHub Copilot authentication failed",
    );
}

/// An unset shell variable must not start the server in place of the command.
#[test]
fn an_empty_path_is_refused() {
    for flag in ["--vertex-import", "--siwc-bind"] {
        let temp = tempfile::tempdir().unwrap();
        let mut child = spawn(temp.path(), &[flag, ""]);
        drop(child.stdin.take());
        let output = finish(child);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && stderr.contains(flag), "{flag}: {stderr}");
    }
}
