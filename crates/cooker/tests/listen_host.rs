//! Which address a start without `server.host` binds, in the real binary.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::process::{Command, Stdio};

#[path = "support/catalog_sources.rs"]
mod catalog_sources_test;

/// Starts cooker on `config` and `envs` until it listens. The address, what it printed on
/// stderr before that, and its log.
fn start(config: &str, envs: &[(&str, &str)]) -> (SocketAddr, String, String) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // The port is written, because the default 8317 may be in use here.
    let config = format!(
        "server: {{port: 0}}\n{config}{}",
        catalog_sources_test::embedded_catalog_sources(root)
    );
    std::fs::write(root.join("config.yaml"), config).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_RUNTIME_DIR", root)
        .env("CK_NO_UPDATE_CHECK", "1")
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut before = String::new();
    let address = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|line| match line.strip_prefix("cooker: listening on ") {
            Some(address) => Some(address.parse::<SocketAddr>().unwrap()),
            None => {
                before.push_str(&line);
                None
            }
        });
    child.kill().unwrap();
    let mut log = String::new();
    child.stdout.take().unwrap().read_to_string(&mut log).unwrap();
    child.wait().unwrap();
    let address = address.unwrap_or_else(|| panic!("cooker did not listen: {before}\n{log}"));
    (address, before, log)
}

const LOCAL_ONLY: &str = "only this computer is accepted";
const OPEN: &str = "anyone may call";

#[test]
fn a_start_without_a_client_key_accepts_this_computer_only() {
    let (address, before, log) = start("", &[]);
    assert_eq!(address.ip().to_string(), "127.0.0.1");
    assert!(
        before.contains(LOCAL_ONLY) && before.contains("server.host"),
        "{before}"
    );
    assert!(!log.contains(OPEN), "{log}");
}

#[test]
fn the_docker_image_setting_keeps_every_interface_and_the_warning() {
    let (address, before, log) = start("", &[("CK_LISTEN_ALL", "1")]);
    assert!(address.ip().is_unspecified(), "{address}");
    assert!(!before.contains(LOCAL_ONLY), "{before}");
    assert!(log.contains(OPEN), "{log}");
}

#[test]
fn a_client_key_keeps_every_interface() {
    let (address, before, log) = start("access: {api-keys: [listen-test]}\n", &[]);
    assert!(address.ip().is_unspecified(), "{address}");
    assert!(!before.contains(LOCAL_ONLY), "{before}");
    assert!(!log.contains(OPEN), "{log}");
}
