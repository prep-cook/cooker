//! `--working-dir` in the real binary: the directory changes before `.env`, the default
//! config and relative paths are read, and `--log-file` opens before the runtime starts
//! and replaces only stdout, so `logging-to-file` still writes `main.log`. Runs a short
//! import command; no network.
use std::process::Command;

fn scratch(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(name).tempdir().unwrap()
}

#[test]
fn working_dir_applies_before_dotenv_config_and_log_paths() {
    let temp = scratch("wd");
    let root = temp.path().to_path_buf();
    let work = root.join("work");
    std::fs::create_dir_all(work.join("auth")).unwrap();
    std::fs::write(
        work.join("config.yaml"),
        "config-version: 8\nserver:\n  port: 0\nobservability:\n  logs:\n    logging-to-file: true\n",
    )
    .unwrap();
    std::fs::write(work.join(".env"), "CK_WRITABLE_PATH=from-dotenv\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args([
            "--working-dir",
            "work",
            "--log-file",
            "process.log",
            "--vertex-import",
            "missing-key.json",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    // Relative to the working directory, not the caller's.
    assert!(work.join("process.log").is_file(), "{stderr}");
    assert!(!root.join("process.log").exists());
    // `.env` from the working directory chose the log directory, the default config
    // there turned on `logging-to-file`, and the import error went to main.log.
    let main_log = std::fs::read_to_string(work.join("from-dotenv/logs/main.log")).unwrap_or_default();
    assert!(
        main_log.contains("missing-key.json"),
        "main.log: {main_log}\nstderr: {stderr}"
    );
    let process_log = std::fs::read_to_string(work.join("process.log")).unwrap();
    assert!(!process_log.contains("missing-key.json"), "{process_log}");
}

/// `--log-file` opens before the runtime starts, so a warning from sizing it lands in
/// the file and not on stdout, even when stdout is not collected.
#[test]
fn a_warning_before_the_runtime_starts_goes_to_the_log_file() {
    let temp = scratch("early-log");
    let root = temp.path().to_path_buf();
    std::fs::create_dir_all(root.join("auth")).unwrap();
    std::fs::write(root.join("config.yaml"), "config-version: 8\nserver:\n  port: 0\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(["--log-file", "process.log", "--vertex-import", "missing-key.json"])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &root)
        .env("TOKIO_WORKER_THREADS", "none")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let process_log = std::fs::read_to_string(root.join("process.log")).unwrap_or_default();
    assert!(
        process_log.contains("ignoring TOKIO_WORKER_THREADS"),
        "process.log: {process_log}\nstdout: {stdout}"
    );
    assert!(!stdout.contains("TOKIO_WORKER_THREADS"), "{stdout}");
}

#[test]
fn first_run_rust_log_from_dotenv_filters_startup_warnings() {
    let root = scratch("dotenv-log");
    std::fs::write(root.path().join(".env"), "RUST_LOG=error\n").unwrap();
    for ambient in [None, Some("warn")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cooker"));
        command
            .args(["--log-file", "process.log", "--vertex-import", "missing-key.json"])
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("TOKIO_WORKER_THREADS", "none");
        if let Some(ambient) = ambient {
            command.env("RUST_LOG", ambient);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let log = std::fs::read_to_string(root.path().join("process.log")).unwrap();
        assert!(log.contains("missing-key.json"), "{log}");
        assert_eq!(
            log.contains("ignoring TOKIO_WORKER_THREADS"),
            ambient.is_some(),
            "{log}"
        );
    }
}

#[test]
fn a_missing_working_dir_fails_before_anything_runs() {
    let output = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(["--working-dir=/nonexistent/cooker-wd", "--vertex-import", "x.json"])
        .current_dir(std::env::temp_dir())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("working directory"), "{stderr}");
}

#[test]
fn malformed_dotenv_quote_does_not_log_its_value() {
    assert_dotenv_diagnostic(
        "# comment\nCK_MANAGEMENT_KEY=\"fake-dotenv-canary",
        "unterminated quoted value",
    );
}

#[test]
fn malformed_dotenv_name_does_not_log_following_lines() {
    assert_dotenv_diagnostic(
        "# comment\nBROKEN!NAME=invalid\nCK_MANAGEMENT_KEY=fake-dotenv-canary\n",
        "invalid variable name",
    );
}

fn assert_dotenv_diagnostic(source: &str, reason: &str) {
    let temp = scratch("dotenv-redaction");
    let root = temp.path();
    std::fs::write(root.join(".env"), source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(["--log-file", "process.log", "--vertex-import", "missing-key.json"])
        .current_dir(root)
        .env_clear()
        .env("TMPDIR", root)
        .output()
        .unwrap();
    let log = std::fs::read_to_string(root.join("process.log")).unwrap();
    for channel in [&output.stdout[..], &output.stderr[..], log.as_bytes()] {
        assert!(
            !String::from_utf8_lossy(channel).contains("fake-dotenv-canary"),
            "malformed .env leaked a value"
        );
    }
    assert!(log.contains(reason) && log.contains("line 2"));
}

#[test]
fn devin_login_does_not_log_untrusted_callback_errors() {
    use std::io::Write as _;
    use std::process::Stdio;
    let temp = scratch("devin-callback-redaction");
    let root = temp.path();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(["--log-file", "process.log", "--devin-login", "--no-browser"])
        .current_dir(root)
        .env_clear()
        .env("TMPDIR", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"http://127.0.0.1/callback?error=denied&error_description=fake-devin-callback-canary\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let log = std::fs::read_to_string(root.join("process.log")).unwrap();
    for channel in [&output.stdout[..], &output.stderr[..], log.as_bytes()] {
        assert!(
            !String::from_utf8_lossy(channel).contains("fake-devin-callback-canary"),
            "Devin login logged callback data"
        );
    }
    assert_eq!(output.status.code(), Some(1));
    assert!(log.contains("Devin authorization input rejected"));
}
