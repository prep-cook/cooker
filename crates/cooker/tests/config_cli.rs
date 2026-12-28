//! Subprocess verification of configuration commands and the counts of client keys.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use ck_server::store::config_store::ConfigStore;
use serde_json::Value;

#[path = "config_cli/online.rs"]
mod online;

fn cooker(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cooker"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env_remove("CK_DB")
        .env_remove("CK_MANAGEMENT_KEY")
        .env_remove("CK_MANAGEMENT_PASSWORD")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy");
    command
}

fn config(home: &Path, args: &[&str]) -> Output {
    cooker(home).arg("config").args(args).output().unwrap()
}

fn success(result: Output) -> Vec<u8> {
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    result.stdout
}

fn refuses(result: Output, reason: &str) {
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

#[test]
fn config_import_and_listener_use_the_existing_database() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path();
    std::fs::write(root.join("import.yaml"), "server: {host: 127.0.0.1, port: 8317}\n").unwrap();
    success(config(root, &["import", "import.yaml"]));
    assert_eq!(success(config(root, &["listener"])), b"127.0.0.1\n8317\nfalse\n");
    assert!(root.join("cooker.db").is_file());
}

#[test]
fn globals_preserve_explicit_environment_and_beside_config_database_precedence() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("settings")).unwrap();
    let mut child = cooker(root)
        .args([
            "--db",
            "selected.db",
            "config",
            "import",
            "-",
            "--config",
            "settings/unused.yaml",
        ])
        .env("CK_DB", "environment.db")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{server: {host: localhost, port: 8319, tls: {enable: true, cert: cert.pem, key: key.pem}}}")
        .unwrap();
    success(child.wait_with_output().unwrap());
    assert_eq!(
        success(config(root, &["listener", "--db", "selected.db"])),
        b"localhost\n8319\ntrue\n"
    );
    assert!(!root.join("environment.db").exists());
    assert!(!root.join("settings/cooker.db").exists());
    std::fs::write(root.join("source.yaml"), "server: {port: 8321}").unwrap();
    success(
        cooker(root)
            .env("CK_DB", "environment.db")
            .args(["config", "import", "source.yaml", "--config", "settings/unused.yaml"])
            .output()
            .unwrap(),
    );
    assert!(root.join("environment.db").is_file());
    assert!(!root.join("settings/cooker.db").exists());
    success(config(
        root,
        &["import", "source.yaml", "--config", "settings/unused.yaml"],
    ));
    assert!(root.join("settings/cooker.db").is_file());
    assert!(!root.join("cooker.db").exists());
}

/// Exports mask secrets unless asked, and never write over an existing file.
fn exports_keep_secrets_private(root: &Path) {
    let masked = success(config(root, &["export", "-o", "masked.json"]));
    assert!(masked.is_empty());
    let masked = std::fs::read(root.join("masked.json")).unwrap();
    assert!(!String::from_utf8_lossy(&masked).contains("fixture-secret-cli"));
    let explicit = success(config(root, &["export", "--secrets"]));
    assert!(String::from_utf8_lossy(&explicit).contains("fixture-secret-cli"));
    let document: Value = serde_json::from_slice(&explicit).unwrap();
    assert_eq!(document["format"], "cooker-config");
    assert_eq!(document["version"], 1);
    assert_eq!(
        explicit,
        format!("{}\n", serde_json::to_string_pretty(&document).unwrap()).as_bytes()
    );
    success(config(root, &["export", "--secrets", "-o", "explicit.json"]));
    assert_eq!(std::fs::read(root.join("explicit.json")).unwrap(), explicit);
    refuses(config(root, &["export", "--secrets", "-o", "masked.json"]), "exists");
    assert_eq!(std::fs::read(root.join("masked.json")).unwrap(), masked);
}

#[test]
fn offline_roundtrip_keeps_secret_exports_private_and_never_changes_the_counts() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path();
    let source = "server: {host: 127.0.0.1, port: 8317}\naccess:\n  api-keys: [{key: fixture-secret-cli, limit: {tokens: 41, reset: never}}]\nupstream:\n  codex: {disable-codex-cloaking: true}\noauth:\n  providers:\n    codex: {chatgpt-keep-alive: true}\n";
    std::fs::write(root.join("source.yaml"), source).unwrap();
    success(config(root, &["import", "source.yaml"]));
    let record = ck_quota::Record {
        generation: 1,
        unit: ck_quota::Unit::Tokens,
        used: 7,
        reset: ck_quota::Reset::Never,
        since: None,
    };
    let counts: ck_quota::Image = [("key-1".to_owned(), record)].into();
    ck_quota::Store::save(&ConfigStore::open_existing(&root.join("cooker.db")).unwrap(), &counts).unwrap();
    exports_keep_secrets_private(root);
    refuses(
        config(root, &["export", "-o", "cooker.db", "--db", "cooker.db"]),
        "must not overwrite",
    );
    refuses(
        config(root, &["import", "masked.json", "--db", "missing.db"]),
        "masked value",
    );
    assert!(!root.join("missing.db").exists());
    success(config(root, &["validate", "explicit.json"]));
    success(config(root, &["import", "explicit.json", "--db", "restored.db"]));
    let owner = ConfigStore::open_existing(&root.join("cooker.db")).unwrap();
    let expected = owner.load().unwrap().config;
    let restored = ConfigStore::open_existing(&root.join("restored.db")).unwrap();
    let actual = restored.load().unwrap().config;
    assert_eq!(actual.oauth_only, expected.oauth_only);
    assert_eq!(actual.for_api_key().document, expected.for_api_key().document);
    let old_rev = owner.snapshot().0;
    owner
        .import_yaml(&source.replace("8317", "8318"), "test", "test config backup")
        .unwrap();
    let newer_rev = owner.snapshot().0;
    assert!(newer_rev > old_rev);
    assert_eq!(success(config(root, &["listener"])), b"127.0.0.1\n8318\nfalse\n");
    success(config(root, &["validate"]));
    let after_publish = success(config(root, &["export", "--secrets"]));
    let after_publish: Value = serde_json::from_slice(&after_publish).unwrap();
    assert_eq!(after_publish["revision"], newer_rev);
    success(config(root, &["backup", "backup.db"]));
    assert_eq!(
        success(config(root, &["listener", "--db", "backup.db"])),
        b"127.0.0.1\n8318\nfalse\n"
    );
    let backup = std::fs::read(root.join("backup.db")).unwrap();
    refuses(config(root, &["backup", "backup.db"]), "exists");
    assert_eq!(std::fs::read(root.join("backup.db")).unwrap(), backup);
    let backup_store = ConfigStore::open_existing(&root.join("backup.db")).unwrap();
    assert_eq!(backup_store.snapshot().0, newer_rev);
    for revision in [old_rev, newer_rev] {
        assert!(backup_store.revision(revision).unwrap().is_some());
    }
    let backup_export = success(config(root, &["export", "--secrets", "--db", "backup.db"]));
    assert_eq!(serde_json::from_slice::<Value>(&backup_export).unwrap(), after_publish);
    refuses(config(root, &["import", "source.yaml"]), "already owned");
    assert_eq!(owner.snapshot().0, newer_rev);
    for file in ["masked.json", "explicit.json", "backup.db"] {
        assert_eq!(
            std::fs::metadata(root.join(file)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(ck_quota::Store::load(&owner).unwrap(), counts);
    assert_eq!(ck_quota::Store::load(&backup_store).unwrap(), counts);
    assert!(ck_quota::Store::load(&restored).unwrap().is_empty());
}

#[test]
fn validation_and_invalid_import_do_not_create_or_replace_a_database() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path();
    std::fs::write(root.join("invalid.yaml"), "server: {port: wrong}").unwrap();
    std::fs::write(root.join("valid.yaml"), "server: {port: 8317}").unwrap();
    refuses(config(root, &["import", "invalid.yaml"]), "port");
    refuses(config(root, &["validate", "invalid.yaml"]), "port");
    std::fs::write(root.join("tls.yaml"), "server: {tls: {enable: true, cert: c.pem}}").unwrap();
    refuses(config(root, &["validate", "tls.yaml"]), "server.tls.key");
    refuses(config(root, &["validate"]), "does not exist");
    refuses(config(root, &["backup", "backup.db"]), "does not exist");
    assert!(!root.join("backup.db").exists());
    success(config(root, &["validate", "valid.yaml"]));
    assert!(!root.join("cooker.db").exists());
    success(config(root, &["import", "valid.yaml"]));
    let before = success(config(root, &["export"]));
    std::fs::write(root.join("valid.yaml"), "server: {port: 8318}").unwrap();
    success(config(root, &["validate", "valid.yaml"]));
    assert!(
        success(config(root, &["export"])) == before,
        "validate committed a revision"
    );
    let before = std::fs::read(root.join("cooker.db")).unwrap();
    refuses(config(root, &["import", "invalid.yaml"]), "port");
    refuses(
        config(
            root,
            &["import", "valid.yaml", "--management-base-url", "http://127.0.0.1:9"],
        ),
        "management revisions request failed",
    );
    assert_eq!(std::fs::read(root.join("cooker.db")).unwrap(), before);
}

#[test]
fn a_refused_value_is_named_by_its_field_and_never_printed() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path();
    // Made up, and assembled so that no source file holds it.
    let value = format!("sk-{}", "0a1b2c3d".repeat(4));
    let relay = format!("{{providers: {{codex: {{live-media-relay: {{enabled: true, public-ip: {value}}}}}}}}}");
    for (yaml, reason) in [
        (
            format!("api-keys: {{claude: [{{name: {value}, keys: [{{api-key: fixture}}]}}]}}\n"),
            "/name: holds a secret or a card number",
        ),
        (
            format!("oauth: {relay}\n"),
            "codex.live-media-relay.public-ip is invalid",
        ),
        (
            format!("metadata: {{chain: ['@self', {value}]}}\n"),
            "metadata.chain[1]: invalid site",
        ),
        (
            format!("metadata: {{chain: [models.dev/{value}/{value}]}}\n"),
            "metadata.chain[0]: invalid access",
        ),
    ] {
        std::fs::write(root.join("import.yaml"), yaml).unwrap();
        for command in ["validate", "import"] {
            let result = config(root, &[command, "import.yaml"]);
            let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
            assert!(!stderr.contains(&value), "{command}: {reason}");
            refuses(result, reason);
        }
    }
    assert!(!root.join("cooker.db").exists());
}

#[test]
fn usd_limits_refuse_two_units_or_none_at_the_member() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = dir.path();
    for (limit, field) in [
        ("tokens: 1, usd: 2, ", "limit.usd"),
        ("", "limit.tokens"),
        ("usd: 0.0000001, ", "limit.usd"),
    ] {
        let source = format!("access: {{api-keys: [{{key: demo-key, limit: {{{limit}reset: day}}}}]}}\n");
        std::fs::write(root.join("source.yaml"), source).unwrap();
        refuses(config(root, &["import", "source.yaml"]), field);
    }
}
