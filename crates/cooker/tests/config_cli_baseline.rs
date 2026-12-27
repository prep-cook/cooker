//! Config commands and help must not start the runtime or depend on a YAML mirror.

use std::path::Path;
use std::process::{Command, Output};

#[path = "support/operator.rs"]
mod operator_test;

#[path = "config_cli_baseline/owner.rs"]
mod owner;

use owner::{MANAGEMENT_KEY, OnlineOwner};

fn scratch(name: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
    std::fs::create_dir(dir.path().join("tmp")).unwrap();
    dir
}

fn cli_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cooker"));
    command
        .current_dir(dir)
        .env_clear()
        .env("TMPDIR", dir.join("tmp"))
        .env("TMP", dir.join("tmp"))
        .env("TEMP", dir.join("tmp"))
        .args(args);
    command
}

fn cli(dir: &Path, args: &[&str]) -> Output {
    cli_command(dir, args).output().unwrap()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn help_never_creates_a_database_and_bad_databases_never_fall_back_to_yaml() {
    let temp = scratch("help");
    let dir = temp.path().to_path_buf();
    for args in [
        vec!["--help"],
        vec!["--db", "nested/chosen.db", "--help"],
        vec!["config", "--help"],
        vec!["config", "validate", "--help", "--db", "nested/chosen.db"],
    ] {
        success(cli(&dir, &args));
        assert!(!dir.join("cooker.db").exists());
        assert!(!dir.join("nested").exists());
    }
    std::fs::write(dir.join("bad.db"), "not SQLite").unwrap();
    std::fs::write(dir.join("config.yaml"), "server:\n  host: 127.0.0.1\n  port: 0\n").unwrap();
    let output = cli(&dir, &["--db", "bad.db", "--config", "config.yaml"]);
    assert!(!output.status.success());
    assert_eq!(std::fs::read_to_string(dir.join("bad.db")).unwrap(), "not SQLite");
}

#[test]
fn import_validate_export_and_backup_share_the_selected_database() {
    let temp = scratch("roundtrip");
    let dir = temp.path().to_path_buf();
    std::fs::write(
        dir.join("source.yaml"),
        "server:\n  port: 8345\naccess:\n  api-keys: [fake-client-secret]\n",
    )
    .unwrap();
    success(cli(&dir, &["--db", "chosen.db", "config", "import", "source.yaml"]));
    assert!(!dir.join("cooker.db").exists());
    std::fs::write(dir.join("source.yaml"), "server:\n  port: wrong\n").unwrap();
    success(cli(&dir, &["config", "validate", "--db", "chosen.db"]));
    let invalid = cli(&dir, &["--db", "chosen.db", "config", "import", "source.yaml"]);
    assert!(!invalid.status.success());
    let redacted = success(cli(&dir, &["config", "export", "--db", "chosen.db"]));
    assert!(!redacted.contains("fake-client-secret"));
    let full = success(cli(&dir, &["--db", "chosen.db", "config", "export", "--secrets"]));
    assert!(full.contains("8345"));
    assert!(full.contains("fake-client-secret"));
    let exported: serde_json::Value = serde_json::from_str(&full).unwrap();
    assert_eq!(exported["format"], "cooker-config");
    std::fs::write(dir.join("export.json"), &full).unwrap();
    success(cli(&dir, &["--db", "chosen.db", "config", "validate", "export.json"]));
    success(cli(&dir, &["--db", "restored.db", "config", "import", "export.json"]));
    let restored = success(cli(&dir, &["--db", "restored.db", "config", "export", "--secrets"]));
    assert_eq!(full, restored);
    success(cli(&dir, &["--db", "chosen.db", "config", "backup", "backup.db"]));
    let backup = success(cli(&dir, &["--db", "backup.db", "config", "export", "--secrets"]));
    assert_eq!(full, backup);
    let overwrite = cli(
        &dir,
        &["--db", "chosen.db", "config", "export", "--output", "chosen.db"],
    );
    assert!(!overwrite.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_cli_writers_publish_one_complete_latest_snapshot() {
    let temp = scratch("process-race");
    let dir = temp.path().to_path_buf();
    std::fs::write(dir.join("initial.yaml"), "server:\n  port: 8500\n").unwrap();
    success(cli(&dir, &["--db", "shared.db", "config", "import", "initial.yaml"]));
    let owner = OnlineOwner::start(&dir, &dir.join("shared.db")).await;
    let children: Vec<_> = (1..=4)
        .map(|writer| {
            let source = format!("writer-{writer}.yaml");
            std::fs::write(dir.join(&source), format!("server:\n  port: {}\n", 8500 + writer)).unwrap();
            Command::new(env!("CARGO_BIN_EXE_cooker"))
                .current_dir(&dir)
                .env_clear()
                .env("TMPDIR", dir.join("tmp"))
                .env("TMP", dir.join("tmp"))
                .env("TEMP", dir.join("tmp"))
                .args([
                    "--db",
                    "shared.db",
                    "--management-base-url",
                    &owner.base,
                    "--password",
                    MANAGEMENT_KEY,
                    "config",
                    "import",
                    &source,
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    std::fs::copy(dir.join("shared.db"), dir.join("copy.db")).unwrap();
    success(cli(&dir, &["--db", "copy.db", "config", "validate"]));
    let mut accepted = 0;
    for child in children {
        let output = child.wait_with_output().unwrap();
        if output.status.success() {
            accepted += 1;
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("HTTP 412"),
                "only an explicit stale-revision conflict may refuse an import: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    assert!(accepted > 0);
    assert_eq!(owner.store.snapshot().0, 1 + accepted);
    assert!((8501..=8504).contains(&owner.runtime.config().port));
    owner.stop().await;
    let exported = success(cli(&dir, &["--db", "shared.db", "config", "export"]));
    let exported: serde_json::Value = serde_json::from_str(&exported).unwrap();
    assert_eq!(exported["revision"], 1 + accepted);
    assert_eq!(&std::fs::read(dir.join("shared.db")).unwrap()[18..20], &[1, 1]);
    let temporary = dir.join(".cooker-work");
    assert!(!temporary.join("coordination.db").exists());
    assert!(
        !std::fs::read_dir(&temporary)
            .unwrap()
            .any(|entry| entry.unwrap().file_type().unwrap().is_dir())
    );
}

#[test]
fn database_flag_overrides_environment_and_environment_overrides_default() {
    let temp = scratch("environment");
    let dir = temp.path().to_path_buf();
    std::fs::write(dir.join("source.yaml"), "server:\n  port: 8345\n").unwrap();
    for args in [
        vec!["config", "import", "source.yaml"],
        vec!["--db", "flag.db", "config", "import", "source.yaml"],
    ] {
        success(
            Command::new(env!("CARGO_BIN_EXE_cooker"))
                .current_dir(&dir)
                .env_clear()
                .env("TMPDIR", dir.join("tmp"))
                .env("TMP", dir.join("tmp"))
                .env("TEMP", dir.join("tmp"))
                .env("CK_DB", "environment.db")
                .args(args)
                .output()
                .unwrap(),
        );
    }
    assert!(dir.join("environment.db").is_file());
    assert!(dir.join("flag.db").is_file());
    assert!(!dir.join("cooker.db").exists());
}

#[test]
fn listener_reports_committed_defaults_and_tls_without_secrets_or_yaml_reads() {
    let temp = scratch("listener");
    let dir = temp.path().to_path_buf();
    for (source, expected) in [
        ("{}\n", "127.0.0.1\n8317\nfalse\n"),
        ("server:\n  host: ''\n", "\n8317\nfalse\n"),
        ("server:\n  port: 0\n", "127.0.0.1\n0\nfalse\n"),
        (
            "server:\n  host: '::1'\n  port: 8443\n  tls: {enable: true, cert: fake-cert.pem, key: fake-private-key.pem}\naccess:\n  api-keys: [fake-client-secret]\n",
            "::1\n8443\ntrue\n",
        ),
    ] {
        std::fs::write(dir.join("source.yaml"), source).unwrap();
        success(cli(&dir, &["--db", "chosen.db", "config", "import", "source.yaml"]));
        std::fs::remove_file(dir.join("source.yaml")).unwrap();
        assert_eq!(
            success(cli(&dir, &["--db", "chosen.db", "config", "listener"])),
            expected
        );
    }
}

#[test]
fn read_commands_refuse_other_schema_versions_and_leave_them_unchanged() {
    let temp = scratch("other-schema");
    let dir = temp.path().to_path_buf();
    std::fs::write(dir.join("source.yaml"), "server:\n  host: 127.0.0.1\n  port: 8345\n").unwrap();
    success(cli(&dir, &["--db", "chosen.db", "config", "import", "source.yaml"]));
    let path = dir.join("chosen.db");
    let mut database = std::fs::read(&path).unwrap();
    for version in [1u32, 3, 4, u32::MAX] {
        // SQLite's user_version is a big-endian u32 in the database header.
        database[60..64].copy_from_slice(&version.to_be_bytes());
        std::fs::write(&path, &database).unwrap();
        for args in [
            vec!["config", "listener"],
            vec!["config", "export"],
            vec!["config", "validate"],
            vec!["config", "backup", "backup.db"],
        ] {
            let mut command = vec!["--db", "chosen.db"];
            command.extend(&args);
            let output = cli(&dir, &command);
            assert!(!output.status.success(), "{version} {args:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("not supported"), "{version} {args:?}: {stderr}");
            assert_eq!(std::fs::read(&path).unwrap(), database, "{version} {args:?}");
        }
    }
    assert!(!dir.join("backup.db").exists());
}

#[path = "support/sign_in_state.rs"]
mod sign_in_state;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_claude_login_connects_through_the_owner_proxy() {
    use ck_server::store::config_store::ConfigStore;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let temp = scratch("claude-proxy");
    let dir = temp.path();
    let database = dir.join("owner.db");
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaml = format!("requests: {{proxy-url: 'http://{}'}}", proxy.local_addr().unwrap());
    ConfigStore::open(&database)
        .unwrap()
        .import_yaml(&yaml, "test", "proxy")
        .unwrap();
    let owner = OnlineOwner::start(dir, &database).await;
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut child = cli_command(
        dir,
        &[
            "--management-base-url",
            &owner.base,
            "--password",
            MANAGEMENT_KEY,
            "--claude-login",
            "--no-browser",
            "--oauth-callback-port",
            &port.to_string(),
        ],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let (state, _) = sign_in_state::sign_in_state(&mut child);
    let mut callback = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        callback,
        "GET /callback?code=test&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .unwrap();
    let connect = async {
        let (stream, _) = proxy.accept().await.unwrap();
        let mut proxy = BufReader::new(stream);
        let mut line = String::new();
        proxy.read_line(&mut line).await.unwrap();
        proxy
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        line
    };
    let line = tokio::time::timeout(std::time::Duration::from_secs(10), connect).await;
    if line.is_err() {
        let _ = child.kill();
    }
    let output = child.wait_with_output().unwrap();
    owner.stop().await;
    assert!(line.unwrap().starts_with("CONNECT platform.claude.com:443 "));
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Claude authentication failed"));
}
