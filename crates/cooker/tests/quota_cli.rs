//! `cooker quota init` and `cooker --config` on a real private directory under `TMPDIR`
//! (slice-1-plan §4, §5): each command is a separate `cooker` process; the lock test holds
//! the quota lock from this test process, a second process to the command.

use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

#[path = "support/catalog_sources.rs"]
mod catalog_sources_test;

const BIN: &str = env!("CARGO_BIN_EXE_cooker");

struct Dir {
    _root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    /// `XDG_RUNTIME_DIR` for a serving `cooker`: its stream pool opens there. The test owns
    /// it instead of borrowing the session's, which a container or CI runner may not set.
    runtime: PathBuf,
}

/// A private root with `config.yaml` whose `quota.directory` is `quota` (relative: it
/// resolves beside the config file).
fn dir(quota: &str) -> Dir {
    let root = tempfile::Builder::new().prefix("cooker-quota-cli-").tempdir().unwrap();
    let config = root.path().join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "server: {{host: 127.0.0.1, port: 0}}\naccess:\n  api-keys: [legacy-key]\n  control-keys:\n    - {{ref: demo, key: demo-key}}\n    - {{ref: other, key: other-key}}\nquota:\n  directory: {quota}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{{api-key: sk-mock-upstream}}]\n      models: [{{name: up-model, alias: fast}}]\n"
        ) + &catalog_sources_test::embedded_catalog_sources(root.path()),
    )
    .unwrap();
    let data = root.path().join(quota);
    let runtime = root.path().join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    Dir {
        _root: root,
        config,
        data,
        runtime,
    }
}

fn init(dir: &Dir, reference: &str, tokens: &str) -> Output {
    update(dir, "init", reference, tokens)
}

fn quota_command(dir: &Dir, verb: &str, reference: &str, tokens: &str) -> Command {
    let mut command = Command::new(BIN);
    command
        .current_dir(&dir.runtime)
        .args(["quota", verb, "--config"])
        .arg(&dir.config)
        .args(["--ref", reference, "--tokens", tokens]);
    command
}

fn update(dir: &Dir, verb: &str, reference: &str, tokens: &str) -> Output {
    bounded(spawn(&mut quota_command(dir, verb, reference, tokens)))
}

/// How long any `cooker` child may run before the test kills it and fails.
const LIMIT: Duration = Duration::from_secs(15);

/// Waits for `child` at most [`LIMIT`]; a child still running is killed and the test fails,
/// so no command can hang the suite.
fn bounded(mut child: Child) -> Output {
    let deadline = Instant::now() + LIMIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("cooker did not exit within {LIMIT:?}: {}", stderr(&out));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn spawn(command: &mut Command) -> Child {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// `cooker --config` for a start that must fail before listening.
fn serve(dir: &Dir) -> Output {
    bounded(spawn(
        Command::new(BIN)
            .arg("--config")
            .arg(&dir.config)
            .env("XDG_RUNTIME_DIR", &dir.runtime),
    ))
}

/// Replaces the config file and removes the config database beside it, so the next start
/// imports the new file: like the old service, a database that exists is the configuration
/// and later starts do not read YAML.
fn rewrite_config(dir: &Dir, text: &str) {
    std::fs::write(&dir.config, text).unwrap();
    let root = dir.config.parent().unwrap();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_string_lossy().starts_with("cooker.db") {
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
        }
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ok(out: &Output) {
    assert!(out.status.success(), "{}: {}", out.status, stderr(out));
}

fn refused(out: &Output, needle: &str) {
    assert!(
        !out.status.success(),
        "succeeded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(stderr(out).contains(needle), "{needle:?} not in {}", stderr(out));
}

fn quota(dir: &Dir) -> String {
    std::fs::read_to_string(dir.data.join("quota.json")).unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn init_writes_revision_one_in_a_private_directory() {
    let dir = dir("data");
    let out = init(&dir, "demo", "100");
    ok(&out);
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":1,"records":{"demo":{"remaining":100}}}"#
    );
    assert_eq!(mode(&dir.data), 0o700);
    assert_eq!(mode(&dir.data.join("quota.json")), 0o600);
    assert!(dir.data.join("quota.json.lock").is_file());
    let entries: Vec<_> = std::fs::read_dir(&dir.data)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries.len(), 2, "no temporary file is left: {entries:?}");
    // Not a word of a key value.
    let printed = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
    for secret in ["demo-key", "legacy-key", "sk-mock-upstream"] {
        assert!(!printed.contains(secret), "{printed}");
        assert!(!quota(&dir).contains(secret));
    }
}

/// Re-init of an existing record is refused and changes nothing. Another record is added
/// under the next revision.
#[test]
fn reinit_is_refused_and_other_records_are_added() {
    let dir = dir("data");
    ok(&init(&dir, "demo", "100"));
    let before = quota(&dir);
    refused(&init(&dir, "demo", "5"), "quota record demo already exists");
    refused(&init(&dir, "demo", "100"), "use quota top-up or quota reset");
    assert_eq!(quota(&dir), before);
    ok(&init(&dir, "other", "0"));
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":2,"records":{"demo":{"remaining":100},"other":{"remaining":0}}}"#
    );
}

#[test]
fn a_corrupt_or_unknown_file_is_refused_and_left_alone() {
    for (bytes, needle) in [
        ("{\"format\":1,\"revision\":", "EOF"),
        (
            r#"{"format":2,"revision":1,"records":{}}"#,
            "unsupported quota format 2",
        ),
        (
            r#"{"format":1,"revision":1,"records":{"demo":{"remaining":-1}}}"#,
            "invalid value",
        ),
    ] {
        let dir = dir("data");
        ok(&init(&dir, "demo", "100"));
        let path = dir.data.join("quota.json");
        std::fs::write(&path, bytes).unwrap();
        refused(&init(&dir, "other", "1"), needle);
        assert_eq!(quota(&dir), bytes);
        refused(&serve(&dir), needle);
        assert_eq!(quota(&dir), bytes);
    }
}

#[test]
fn a_lock_held_by_another_process_is_refused() {
    let dir = dir("data");
    ok(&init(&dir, "demo", "100"));
    let before = quota(&dir);
    let held = ck_utils::JsonFile::open(&dir.data, "quota.json").unwrap();
    refused(&init(&dir, "other", "1"), "owned by another cooker process");
    refused(&serve(&dir), "owned by another cooker process");
    assert_eq!(quota(&dir), before);
    drop(held);
    ok(&init(&dir, "other", "1"));
}

#[test]
fn a_relative_quota_directory_resolves_beside_the_config_file() {
    let dir = dir("state/quota");
    // Run from elsewhere: the working directory does not matter.
    let out = bounded(spawn(
        Command::new(BIN)
            .current_dir("/")
            .args(["quota", "init", "--config"])
            .arg(&dir.config)
            .args(["--ref", "demo", "--tokens", "3"]),
    ));
    ok(&out);
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":1,"records":{"demo":{"remaining":3}}}"#
    );
}

#[test]
fn init_refuses_an_unknown_ref_and_an_invalid_config() {
    let dir = dir("data");
    refused(
        &init(&dir, "legacy-key", "1"),
        "legacy-key is not a ref in access.control-keys",
    );
    refused(&init(&dir, "demo", "-1"), "--tokens");
    assert!(!dir.data.exists(), "nothing was created");
    let text = std::fs::read_to_string(&dir.config).unwrap();
    rewrite_config(&dir, &text.replace("quota:\n  directory: data\n", ""));
    refused(
        &init(&dir, "demo", "1"),
        "quota.directory is required when access.control-keys is set",
    );
    refused(
        &serve(&dir),
        "quota.directory is required when access.control-keys is set",
    );
    rewrite_config(&dir, "server: {port: 1}\nrouting: [a]\n");
    refused(&serve(&dir), "routing must be a mapping");
}

/// A valid start listens (`server.port: 0` takes an ephemeral port) while it holds the quota
/// lock; SIGTERM shuts it down cleanly, the file is unchanged, and the lock is released.
/// (Track D's `serve_assembles_then_stops_short_of_listening` checked the pre-server stop,
/// which no longer exists.)
#[test]
fn serve_listens_then_shuts_down_cleanly_on_sigterm() {
    let dir = dir("data");
    ok(&init(&dir, "demo", "100"));
    let mut child = spawn(
        Command::new(BIN)
            .arg("--config")
            .arg(&dir.config)
            .env("XDG_RUNTIME_DIR", &dir.runtime),
    );
    let mut pipe = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut log = Vec::new();
        let mut buf = [0u8; 1024];
        let mut told = false;
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            log.extend_from_slice(&buf[..n]);
            if !told && String::from_utf8_lossy(&log).contains("listening on") {
                told = true;
                let _ = tx.send(());
            }
        }
        String::from_utf8_lossy(&log).into_owned()
    });
    if rx.recv_timeout(LIMIT).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("cooker did not listen: {}", reader.join().unwrap());
    }
    refused(&init(&dir, "other", "1"), "is already owned");
    refused(&update(&dir, "top-up", "demo", "7"), "is already owned");
    let pid = child.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    let out = bounded(child);
    let log = reader.join().unwrap();
    assert!(out.status.success(), "{}: {log}", out.status);
    assert!(log.contains("shutting down"), "{log}");
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":1,"records":{"demo":{"remaining":100}}}"#
    );
    ok(&init(&dir, "other", "1"));
}

fn open_config(dir: &Dir) -> ck_server::store::config_store::ConfigStore {
    ck_server::store::config_store::ConfigStore::open_existing(&dir.config.with_file_name("cooker.db")).unwrap()
}

#[test]
fn top_up_and_reset_use_the_published_config_and_saved_balance() {
    let dir = dir("state/quota");
    ok(&init(&dir, "demo", "10"));
    ok(&init(&dir, "other", "21"));
    let before = open_config(&dir).load().unwrap();
    let yaml = std::fs::read_to_string(&dir.config).unwrap();
    std::fs::write(&dir.config, yaml.replace("state/quota", "stale-yaml")).unwrap();

    let out = update(&dir, "top-up", "demo", "7");
    ok(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("quota record demo"));
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":3,"records":{"demo":{"remaining":17},"other":{"remaining":21}}}"#
    );
    ok(&update(&dir, "top-up", "demo", "0"));
    ok(&update(&dir, "reset", "demo", "3"));
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":5,"records":{"demo":{"remaining":3},"other":{"remaining":21}}}"#
    );
    ok(&update(&dir, "reset", "demo", "3"));
    ok(&update(&dir, "reset", "demo", "0"));
    assert_eq!(
        quota(&dir),
        r#"{"format":1,"revision":7,"records":{"demo":{"remaining":0},"other":{"remaining":21}}}"#
    );
    assert!(!dir.config.with_file_name("stale-yaml").exists());
    let after = open_config(&dir).load().unwrap();
    assert_eq!((after.rev, after.text), (before.rev, before.text));
}

#[test]
fn top_up_and_reset_cannot_create_a_record_or_grant_to_a_removed_ref() {
    let dir = dir("data");
    let db = dir.config.with_file_name("cooker.db");
    for verb in ["top-up", "reset"] {
        let out = update(&dir, verb, "demo", "7");
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(!db.exists(), "an update must not import YAML");
        assert!(!dir.data.exists());
    }
    ok(&init(&dir, "demo", "10"));
    let before = quota(&dir);
    for verb in ["top-up", "reset"] {
        refused(&update(&dir, verb, "other", "7"), "not initialized");
        refused(&update(&dir, verb, "missing", "7"), "not a ref in access.control-keys");
        refused(&update(&dir, verb, "demo", "-1"), "--tokens");
        refused(&update(&dir, verb, "demo", "18446744073709551616"), "--tokens");
    }
    let yaml = std::fs::read_to_string(&dir.config).unwrap();
    open_config(&dir)
        .import_yaml(
            &yaml.replace("    - {ref: demo, key: demo-key}\n", ""),
            "test",
            "remove ref",
        )
        .unwrap();
    for verb in ["top-up", "reset"] {
        refused(&update(&dir, verb, "demo", "7"), "not a ref in access.control-keys");
    }
    assert_eq!(quota(&dir), before);
}

#[test]
fn offline_grants_refuse_config_ownership_even_when_the_quota_file_is_free() {
    let dir = dir("data");
    ok(&init(&dir, "demo", "10"));
    let before = quota(&dir);
    let owner = open_config(&dir);
    drop(ck_utils::JsonFile::open(&dir.data, "quota.json").unwrap());
    refused(&init(&dir, "other", "1"), "is already owned");
    refused(&update(&dir, "top-up", "demo", "7"), "is already owned");
    refused(&update(&dir, "reset", "demo", "7"), "is already owned");
    assert_eq!(quota(&dir), before);
    drop(owner);
    ok(&update(&dir, "top-up", "demo", "7"));
}

#[test]
fn offline_updates_refuse_quota_ownership_with_a_free_config_database() {
    let dir = dir("data");
    ok(&init(&dir, "demo", "10"));
    let before = quota(&dir);
    let held = ck_utils::JsonFile::open(&dir.data, "quota.json").unwrap();
    drop(open_config(&dir));
    for verb in ["top-up", "reset"] {
        refused(&update(&dir, verb, "demo", "7"), "owned by another cooker process");
    }
    assert_eq!(quota(&dir), before);
    drop(held);
    ok(&update(&dir, "reset", "demo", "7"));
}

#[test]
fn simultaneous_top_ups_save_exactly_the_acknowledged_grants() {
    let dir = dir("data");
    ok(&init(&dir, "demo", "10"));
    let a = spawn(&mut quota_command(&dir, "top-up", "demo", "7"));
    let b = spawn(&mut quota_command(&dir, "top-up", "demo", "7"));
    let mut accepted = 0;
    for out in [bounded(a), bounded(b)] {
        if out.status.success() {
            assert!(!out.stdout.is_empty());
            accepted += 1;
        } else {
            refused(&out, "is already owned");
            assert!(out.stdout.is_empty());
        }
    }
    assert!(accepted > 0, "at least one top-up must acquire ownership");
    let image: serde_json::Value = serde_json::from_str(&quota(&dir)).unwrap();
    assert_eq!(image["revision"], accepted + 1);
    assert_eq!(image["records"]["demo"]["remaining"], 10 + 7 * accepted);
}

#[test]
fn top_up_write_failure_prints_no_acknowledgement_and_keeps_the_old_image() {
    const FILE_LIMIT: libc::rlim_t = 128 * 1024;
    let dir = dir("data");
    ok(&init(&dir, "demo", "10"));
    let mut image: serde_json::Value = serde_json::from_str(&quota(&dir)).unwrap();
    let records = image["records"].as_object_mut().unwrap();
    for n in 0..5_000 {
        records.insert(format!("fixture-sibling-{n}"), serde_json::json!({"remaining": 21}));
    }
    let before = image.to_string();
    assert!(before.len() as u64 > FILE_LIMIT);
    let db_size = std::fs::metadata(dir.config.with_file_name("cooker.db")).unwrap().len();
    assert!(db_size < FILE_LIMIT, "the limit must allow the config owner to open");
    std::fs::write(dir.data.join("quota.json"), &before).unwrap();

    let mut command = quota_command(&dir, "top-up", "demo", "7");
    // Only the isolated child gets the limit. Ignore SIGXFSZ so write returns EFBIG and the
    // actual error/cleanup/acknowledgement path runs after a partial temporary write.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: FILE_LIMIT,
                rlim_max: FILE_LIMIT,
            };
            if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = bounded(spawn(&mut command));
    refused(&out, "update ");
    assert!(stderr(&out).contains("File too large"));
    assert!(out.stdout.is_empty(), "a failed grant must not print success");
    assert!(quota(&dir) == before, "the previous complete image must remain");
    assert_eq!(std::fs::read_dir(&dir.data).unwrap().count(), 2);

    // A new process reads the old complete balance and advances it exactly once.
    ok(&update(&dir, "top-up", "demo", "7"));
    image["revision"] = 2.into();
    image["records"]["demo"]["remaining"] = 17.into();
    let after: serde_json::Value = serde_json::from_str(&quota(&dir)).unwrap();
    assert!(after == image, "expected one grant; siblings unchanged");
}
