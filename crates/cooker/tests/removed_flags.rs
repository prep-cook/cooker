//! Home mode is gone: its flags are unknown flags and its environment variables are
//! ordinary unread variables. Runs a short import command; no network.
use std::process::{Command, Output};

fn run(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", dir)
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

#[test]
fn home_flags_are_unknown_and_home_variables_start_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    std::fs::write(dir.join("config.yaml"), "config-version: 8\nserver:\n  port: 0\n").unwrap();
    let import = ["--vertex-import", "missing-key.json"];
    for flag in [&["--home-jwt", "fake-jwt"][..], &["--home-disable-cluster-discovery"]] {
        let args: Vec<&str> = flag.iter().chain(&import).copied().collect();
        let output = run(dir, &args, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{flag:?} was accepted: {stderr}");
        assert!(stderr.contains(flag[0].trim_start_matches('-')), "{flag:?}: {stderr}");
    }
    let plain = run(dir, &import, &[]);
    let with_env = run(dir, &import, &[("HOME_JWT", "fake-jwt"), ("home_jwt", "fake-jwt")]);
    let stderr = String::from_utf8_lossy(&plain.stderr);
    assert!(stderr.contains("missing-key.json"), "{stderr}");
    assert_eq!(plain.status.code(), Some(1));
    assert_eq!(with_env.status.code(), Some(1));
    let output = [with_env.stdout, with_env.stderr].concat();
    assert!(
        !String::from_utf8_lossy(&output).to_ascii_lowercase().contains("jwt"),
        "{}",
        String::from_utf8_lossy(&output)
    );
}

#[test]
fn local_model_is_a_documented_flag_but_go_spellings_and_values_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let help = run(dir, &["--local-model", "--help"], &[]);
    assert!(help.status.success(), "{}", String::from_utf8_lossy(&help.stderr));
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("--local-model"),
        "the documented flag is missing from help"
    );
    assert!(!dir.join("cooker.db").exists(), "help opened a database");

    for args in [
        &["-config", "config.yaml"][..],
        &["-local-model", "--vertex-import", "x.json"],
        &["--local-model=true"],
    ] {
        let output = run(dir, args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?} was accepted");
        assert!(!dir.join("cooker.db").exists(), "{args:?} opened a database");
    }
    // An interface that does not exist: the scan finds nothing and sends nothing.
    let output = run(
        dir,
        &[
            "--discover-json",
            "--discover-timeout",
            "0",
            "--discover-include",
            "cooker-none0",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<serde_json::Value>(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
    assert!(!dir.join("cooker.db").exists());
}

#[test]
fn config_and_quota_reject_the_local_model_flag() {
    let temp = tempfile::tempdir().unwrap();
    for args in [
        &["--local-model", "quota", "init", "--ref", "test", "--tokens", "1"][..],
        &["--local-model", "config", "export"],
    ] {
        let output = run(temp.path(), args, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("--local-model cannot be used with"), "{stderr}");
        assert!(!temp.path().join("cooker.db").exists(), "{args:?}");
    }
}

#[test]
fn a_possible_plugin_flag_before_discover_json_opens_no_database() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::write(dir.join("config.yaml"), "port: 0\n").unwrap();
    // Discovery loads no plugin, so the unknown flag is refused, as when it follows
    // --discover-json, and nothing is imported or logged first.
    let output = run(
        dir,
        &[
            "--config",
            "config.yaml",
            "--mine",
            "--discover-json",
            "--discover-include",
            "cooker-none0",
        ],
        &[],
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "{}", String::from_utf8_lossy(&output.stdout));
    assert!(!dir.join("cooker.db").exists());
}
