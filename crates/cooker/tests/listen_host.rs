//! Which address a start without `server.host` or `server.port` binds, in the real binary.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Stdio};

#[path = "support/catalog_sources.rs"]
mod catalog_sources_test;

/// Spawns cooker in `root` on `config` and `envs`.
fn spawn(root: &Path, config: &str, envs: &[(&str, &str)]) -> Child {
    let config = format!("{config}{}", catalog_sources_test::embedded_catalog_sources(root));
    std::fs::write(root.join("config.yaml"), config).unwrap();
    Command::new(env!("CARGO_BIN_EXE_cooker"))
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
        .unwrap()
}

/// Starts cooker on `config` and `envs` until it listens. The address, what it printed on
/// stderr before that, and its log.
fn start(config: &str, envs: &[(&str, &str)]) -> (SocketAddr, String, String) {
    let temp = tempfile::tempdir().unwrap();
    // The port is written, because the default 8317 may be in use here.
    let mut child = spawn(temp.path(), &format!("server: {{port: 0}}\n{config}"), envs);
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

#[test]
fn startup_without_a_runtime_directory_names_the_environment_variable() {
    let temp = tempfile::tempdir().unwrap();
    let mut child = spawn(temp.path(), "server: {port: 0}\n", &[("XDG_RUNTIME_DIR", "")]);
    let mut seen = String::new();
    for line in BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
    {
        if line.starts_with("cooker: listening on ") {
            child.kill().unwrap();
            break;
        }
        seen.push_str(&line);
        seen.push('\n');
    }
    assert!(!child.wait().unwrap().success());
    assert!(
        seen.lines()
            .any(|line| line == "Error: the stream store directory: set XDG_RUNTIME_DIR"),
        "{seen}"
    );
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

/// A file without `server.port` starts on 8317. Something else may hold that port here; the
/// refusal then names it.
#[test]
fn a_start_with_a_file_without_a_port_uses_8317() {
    let temp = tempfile::tempdir().unwrap();
    let mut child = spawn(temp.path(), "server: {host: 127.0.0.1}\n", &[]);
    let mut seen = String::new();
    let named = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find(|line| {
            seen.push_str(line);
            line.starts_with("cooker: listening on ") || line.contains(":8317")
        })
        .is_some_and(|line| line.contains("127.0.0.1:8317"));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(named, "{seen}");
}
