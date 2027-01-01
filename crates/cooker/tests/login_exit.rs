//! A login or import command that stores nothing exits non-zero and says why on stderr.
//! Every failure is made locally: a missing file, a held callback port, a refused
//! callback, a proxy nothing listens on, or a loopback proxy that refuses.
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc::{Receiver, channel};

#[path = "support/login_command.rs"]
mod login_command;
use login_command::{LIMIT, Running, browser_login_on_a_port, command, free_port, in_query};

/// A proxy that nothing listens on.
fn dead_proxy() -> String {
    format!("http://127.0.0.1:{}", free_port())
}

fn spawn(dir: &std::path::Path, args: &[&str]) -> Running {
    spawn_through(dir, args, &dead_proxy())
}

/// The command with `proxy` as `requests.proxy-url`.
fn spawn_through(dir: &std::path::Path, args: &[&str], proxy: &str) -> Running {
    Running::start(command(dir, args, proxy))
}

/// The command of a browser login on `port`.
fn on_port(dir: &std::path::Path, flag: &str, port: u16, proxy: &str) -> Command {
    let args = [flag, "--no-browser", "--oauth-callback-port", &port.to_string()];
    command(dir, &args, proxy)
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
    let mut running = spawn(temp.path(), args);
    running.say(b"");
    assert_failed(&running.finish(), message);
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
    let proxy = dead_proxy();
    let (mut running, port, page) =
        browser_login_on_a_port(|port| on_port(temp.path(), "--claude-login", port, &proxy));
    let state = in_query(&page, "state").unwrap();
    running.call_back(port, &format!("/callback?error=access_denied&state={state}"));
    assert_failed(&running.finish(), "Claude authentication failed");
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
    let running = spawn_through(temp.path(), &["--codex-device-login", "--no-browser"], &proxy);
    assert_failed(&running.finish(), "Codex authentication failed");
    assert_eq!(seen.recv_timeout(LIMIT).unwrap(), connect);

    let temp = tempfile::tempdir().unwrap();
    let (mut running, port, page) = browser_login_on_a_port(|port| on_port(temp.path(), "--codex-login", port, &proxy));
    let state = in_query(&page, "state").unwrap();
    running.call_back(port, &format!("/auth/callback?code=fake&state={state}"));
    assert_failed(&running.finish(), "Codex authentication failed");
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
        let output = spawn(temp.path(), &[flag, ""]).finish();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && stderr.contains(flag), "{flag}: {stderr}");
    }
}
