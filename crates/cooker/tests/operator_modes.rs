//! Operator bootstrap failures must be visible to the caller and must not claim a database.
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use ck_server::store::config_store::ConfigStore;

fn cli(root: &Path, args: &[&str]) -> Output {
    // Drop any controlling terminal inherited from the test runner.
    use std::os::unix::process::CommandExt as _;
    let mut command = Command::new(env!("CARGO_BIN_EXE_cooker"));
    // SAFETY: setsid is async-signal-safe; the child does no other work before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let runtime = root.join("run");
    std::fs::create_dir_all(&runtime).unwrap();
    command
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_RUNTIME_DIR", runtime)
        .stdin(Stdio::null())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn standalone_tui_bind_error_exits_nonzero() {
    let temp = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(
        temp.path().join("config.yaml"),
        format!(
            "server: {{host: 127.0.0.1, port: {}}}\n",
            port.local_addr().unwrap().port()
        ),
    )
    .unwrap();
    let out = cli(temp.path(), &["--tui", "--standalone"]);
    assert!(!out.status.success(), "embedded bind error returned success");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("listen on") && stderr.contains("Address already in use"),
        "{stderr}"
    );
}

#[test]
fn remote_tui_terminal_error_exits_nonzero() {
    let temp = tempfile::tempdir().unwrap();
    let out = cli(temp.path(), &["--tui", "--management-base-url", "http://127.0.0.1:1"]);
    assert!(!out.status.success(), "remote terminal error returned success");
    assert!(String::from_utf8_lossy(&out.stderr).contains("remote TUI"));
    assert!(!temp.path().join("cooker.db").exists());
}

#[test]
fn bare_tui_does_not_take_ownership_or_initialize_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let database = root.join("cooker.db");
    let store = Arc::new(ConfigStore::open(&database).unwrap());
    store
        .import_yaml(
            "management: {base-url: 'http://127.0.0.1:1'}",
            "test",
            "tui reads this owner",
        )
        .unwrap();
    let before = std::fs::read(&database).unwrap();
    let out = cli(root, &["--tui"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("remote TUI") && !stderr.contains("already owned"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
    assert!(!root.join("cooker.db.credentials").exists());
    drop(store);
    std::fs::remove_file(database).unwrap();
    let out = cli(root, &["--tui"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("remote TUI"));
    assert!(!root.join("cooker.db").exists() && !root.join("cooker.db.credentials").exists());
}

#[test]
fn remote_destination_without_client_operation_is_refused_before_database_creation() {
    assert_refused_mode(
        &["--management-base-url", "http://127.0.0.1:1"],
        "requires a client operation",
    );
}

#[test]
fn standalone_without_tui_is_refused_before_database_creation() {
    assert_refused_mode(&["--standalone"], "--standalone requires --tui");
}

#[test]
fn remote_destination_with_only_standalone_tui_is_refused_before_database_creation() {
    assert_refused_mode(
        &["--tui", "--standalone", "--management-base-url", "http://127.0.0.1:1"],
        "requires a client operation",
    );
}

fn assert_refused_mode(flags: &[&str], message: &str) {
    let temp = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(
        temp.path().join("config.yaml"),
        format!(
            "server: {{host: 127.0.0.1, port: {}}}\n",
            port.local_addr().unwrap().port()
        ),
    )
    .unwrap();
    let out = cli(temp.path(), flags);
    assert!(
        !temp.path().join("cooker.db").exists(),
        "invalid mode created a database: {flags:?}"
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(message), "{stderr}");
}
