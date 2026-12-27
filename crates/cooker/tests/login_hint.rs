//! `--codex-login` says how to finish when no browser on this machine can reach it, as the
//! other browser sign-ins do.
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "support/sign_in_state.rs"]
mod sign_in_state;
use sign_in_state::sign_in_state;

const LIMIT: Duration = Duration::from_secs(60);

/// What the command prints until the callback refuses the sign-in.
fn output(browser_flags: &[&str]) -> (u16, String) {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.yaml"),
        "config-version: 8\nserver:\n  port: 0\n",
    )
    .unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(["--codex-login", "--oauth-callback-port", &port.to_string()])
        .args(browser_flags)
        .current_dir(temp.path())
        .env_clear()
        // No opener is found on an empty path, as in a container or over SSH.
        .env("PATH", temp.path())
        .env("HOME", temp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (state, printed) = sign_in_state(&mut child);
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
    let request = format!("GET /auth/callback?error=access_denied&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    callback.write_all(request.as_bytes()).unwrap();
    callback.set_read_timeout(Some(LIMIT)).unwrap();
    let _ = callback.read_to_end(&mut Vec::new());
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the command did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    (port, printed + &String::from_utf8_lossy(&output.stdout))
}

#[test]
fn codex_login_without_a_browser_says_how_to_finish() {
    for flags in [&[][..], &["--no-browser"][..]] {
        let (port, stdout) = output(flags);
        // The words depend on whether this test itself runs in a container.
        let tunnel = stdout.contains(&format!("ssh -L {port}:127.0.0.1:{port}"));
        let container = stdout.contains(&format!("Sign-in port {port} has to be reached through the host."));
        assert!(tunnel || container, "{flags:?}: {stdout}");
        assert!(
            stdout.contains("Visit the following URL to continue authentication:\nhttps://"),
            "{flags:?}: {stdout}"
        );
    }
}
