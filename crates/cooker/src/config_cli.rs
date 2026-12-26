//! Explicit online imports require the remote owner; offline writes require sole database ownership.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use ck_config::resources;
use ck_server::store::config_store::{AlreadyOwned, ConfigStore};
use clap::Subcommand;

#[derive(Clone, Subcommand)]
pub(crate) enum Command {
    /// Atomically replace config from YAML or a versioned JSON export (- for stdin).
    Import { file: PathBuf },
    /// Export versioned JSON; secrets are redacted unless --secrets is given.
    Export {
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        secrets: bool,
    },
    /// Validate YAML/JSON without writing, or validate stored config when omitted.
    Validate { file: Option<PathBuf> },
    /// Create a consistent SQLite backup, including revision history and secrets.
    Backup { file: PathBuf },
    /// Print committed host, port and TLS-enabled boolean on three separate lines.
    Listener,
}

fn read_config(file: &Path) -> anyhow::Result<String> {
    if file == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok(text)
    } else {
        std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))
    }
}

/// The resources of an export or a config file, whose client keys keep the ids `current` has for
/// them; also whether it was an export, which states its ids itself.
fn import_config(text: &str, current: &[resources::Resource]) -> anyhow::Result<(Vec<resources::Resource>, bool)> {
    // A JSON object that states a format is an export, whose own error stands. Anything else
    // is a config file (YAML also has flow mappings), whose reader names the setting.
    if serde_json::from_str::<serde_json::Value>(text).is_ok_and(|v| v.get("format").is_some()) {
        Ok((resources::import_json(text)?, true))
    } else {
        Ok((resources::import_file(text, current)?, false))
    }
}

fn existing(db: &Path) -> anyhow::Result<ConfigStore> {
    anyhow::ensure!(
        db.is_file(),
        "config database {} does not exist; run config import first",
        db.display()
    );
    match ConfigStore::open_existing(db) {
        // A running owner keeps publishing complete single-file snapshots: reading one
        // is not a competing mutation.
        Err(error) if error.is::<AlreadyOwned>() => ConfigStore::open_published(db),
        result => result,
    }
}

fn export(store: &ConfigStore, secrets: bool) -> anyhow::Result<String> {
    let (revision, all) = store.snapshot()?;
    Ok(format!("{:#}\n", resources::export_json(revision, &all, secrets)))
}

fn import(db: &Path, file: &Path, management_base_url: Option<&str>, password: &str) -> anyhow::Result<()> {
    let text = read_config(file)?;
    // Parse and validate before creating a database; replace commits atomically.
    let (resources, exported) = import_config(&text, &[])?;
    if let Some(management_base_url) = management_base_url {
        anyhow::ensure!(!management_base_url.trim().is_empty(), "invalid management URL");
        let key = crate::management_key::resolve(password)?;
        // The server knows the ids of its client keys; a config file does not.
        let document = if exported {
            resources::export_json(0, &resources, true)
        } else {
            resources::document(&resources, false)
        };
        let (revision, restart) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(
                crate::management_client::Client::new(management_base_url, &key)
                    .import_config(document.to_string(), exported),
            )?;
        println!("Imported revision {revision} through the management API");
        if restart {
            println!("Restart the server to apply the settings it reads only at startup");
        }
        return Ok(());
    }
    let message = format!("import {}", file.display());
    if !db.exists() {
        // Resource parsing does not resolve redacted secrets or validate the full config.
        ConfigStore::memory().replace(resources.clone(), "cli", &message, true)?;
    }
    let store = ConfigStore::open(db)?;
    let (resources, _) = import_config(&text, &store.snapshot()?.1)?;
    let done = store.replace(resources, "cli", &message, false)?;
    println!("Imported revision {} into {}", done.rev, db.display());
    Ok(())
}

/// Writes the export to a new private file, or to standard output without `output`.
fn write_export(db: &Path, output: Option<PathBuf>, secrets: bool) -> anyhow::Result<()> {
    let text = export(&existing(db)?, secrets)?;
    match output {
        Some(file) => {
            anyhow::ensure!(file != db, "export must not overwrite the config database");
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            options
                .open(&file)
                .with_context(|| format!("create {}", file.display()))?
                .write_all(text.as_bytes())?;
        }
        None => std::io::stdout().write_all(text.as_bytes())?,
    }
    Ok(())
}

pub(crate) fn run(
    db: &Path,
    command: Command,
    management_base_url: Option<&str>,
    password: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        management_base_url.is_none() || matches!(&command, Command::Import { .. }),
        "online config commands currently support import only"
    );
    match command {
        Command::Import { file } => import(db, &file, management_base_url, password)?,
        Command::Export { output, secrets } => write_export(db, output, secrets)?,
        Command::Validate { file } => {
            match file {
                Some(file) => {
                    let text = read_config(&file)?;
                    let store = if db.is_file() {
                        existing(db)?
                    } else {
                        ConfigStore::memory()
                    };
                    let (parsed, _) = import_config(&text, &store.snapshot()?.1)?;
                    store.replace(parsed, "cli", "validate", true)?;
                }
                None => {
                    existing(db)?.load().map_err(|e| anyhow::anyhow!("{e}"))?;
                }
            }
            println!("Configuration is valid");
        }
        Command::Backup { file } => existing(db)?.backup(&file)?,
        Command::Listener => {
            let config = existing(db)?.load().map_err(|e| anyhow::anyhow!("{e}"))?.config;
            let host = ck_server::net::listener::host(&config);
            anyhow::ensure!(
                !host.contains(['\r', '\n']),
                "configured listener host contains line breaks"
            );
            let tls = config
                .document
                .get("server")
                .and_then(|server| server.get("tls"))
                .and_then(|tls| tls.get("enable"))
                .and_then(|enable| enable.as_bool())
                .unwrap_or(false);
            println!("{host}\n{}\n{tls}", config.port);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Args;
    use clap::Parser as _;

    #[test]
    fn config_commands_parse_global_database_before_or_after_command() {
        for args in [
            vec!["cooker", "--db", "selected.db", "config", "validate"],
            vec!["cooker", "config", "validate", "--db", "selected.db"],
        ] {
            let cli = crate::parse_args(&args).unwrap();
            assert_eq!(cli.db, "selected.db");
            assert!(matches!(
                cli.command,
                Some(crate::Command::Config {
                    command: Command::Validate { file: None }
                })
            ));
        }
        assert!(
            Args::try_parse_from(["cooker", "--config", "config"])
                .unwrap()
                .command
                .is_none()
        );
    }

    #[test]
    fn exports_hide_secrets_unless_requested_and_invalid_import_does_not_create_a_database() {
        let store = ConfigStore::memory_with("access:\n  api-keys: [fake-client-secret]\nserver:\n  port: 8317\n");
        assert!(!export(&store, false).unwrap().contains("fake-client-secret"));
        assert!(export(&store, true).unwrap().contains("fake-client-secret"));
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let db = dir.join("invalid.db");
        let yaml = dir.join("invalid.yaml");
        std::fs::write(&yaml, "server:\n  port: wrong\n").unwrap();
        let cli = Args::try_parse_from([
            "cooker",
            "--db",
            db.to_str().unwrap(),
            "config",
            "import",
            yaml.to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::Command::Config { command }) = cli.command else {
            panic!("expected config command")
        };
        assert!(run(&db, command, None, "").is_err());
        assert!(!db.exists());
        assert!(existing(&dir.join("missing.db")).is_err());
        assert!(!dir.join("missing.db").exists());
    }

    #[test]
    fn a_file_with_a_repeated_client_key_neither_starts_nor_imports() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yaml");
        std::fs::write(&file, "access:\n  api-keys: [fake-repeated, fake-repeated]\n").unwrap();
        let db = temp.path().join("started.db");
        let started = crate::load_config(&db, &file, cooker::FirstImport::Required).map(|_| ());
        let imported = import(&temp.path().join("imported.db"), &file, None, "").map(|_| ());
        for refused in [started, imported] {
            let error = format!("{:#}", refused.unwrap_err());
            assert!(
                error.contains("access.api-keys[1] repeats access.api-keys[0]"),
                "{error}"
            );
            assert!(!error.contains("fake-repeated"), "{error}");
        }
    }

    #[test]
    fn a_strategy_word_is_checked_at_first_start_and_at_import() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yaml");
        let read = |word: &str| {
            std::fs::write(&file, format!("routing: {{strategy: {word}}}\n")).unwrap();
            let db = temp.path().join(format!("{word}-started.db"));
            let started = crate::load_config(&db, &file, cooker::FirstImport::Required).map(|_| ());
            let imported = import(&temp.path().join(format!("{word}-imported.db")), &file, None, "");
            [started, imported]
        };
        for word in [
            "random",
            "round-robin",
            "fill-first",
            "weighted-round-robin",
            "soonest-reset",
        ] {
            for accepted in read(word) {
                accepted.unwrap();
            }
        }
        for word in ["reset-first", "sticky"] {
            for refused in read(word) {
                let error = format!("{:#}", refused.unwrap_err());
                assert!(error.contains("routing.strategy must be "), "{word}: {error}");
            }
            assert!(!temp.path().join(format!("{word}-imported.db")).exists());
        }
        // A flow mapping begins as an export does; its refusal still names the setting.
        std::fs::write(&file, "{routing: {strategy: wrr}}\n").unwrap();
        let refused = import(&temp.path().join("flow.db"), &file, None, "").unwrap_err();
        let error = format!("{refused:#}");
        assert!(error.contains("routing.strategy must be "), "{error}");
    }

    #[test]
    fn an_unreadable_bootstrap_timeout_neither_starts_nor_imports() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yaml");
        std::fs::write(&file, "upstream:\n  codex:\n    stream-bootstrap-timeout: never\n").unwrap();
        let db = temp.path().join("started.db");
        let started = crate::load_config(&db, &file, cooker::FirstImport::Required).map(|_| ());
        let imported = import(&temp.path().join("imported.db"), &file, None, "");
        for refused in [started, imported] {
            let error = format!("{:#}", refused.unwrap_err());
            assert!(
                error.contains("upstream.codex.stream-bootstrap-timeout must be "),
                "{error}"
            );
        }
    }

    #[test]
    fn json_export_preserves_oauth_scope() {
        let source = "upstream:\n  codex:\n    disable-codex-cloaking: true\noauth:\n  providers:\n    codex:\n      chatgpt-keep-alive: true\n";
        let original = ConfigStore::memory_with(source);
        let expected = original.load().unwrap().config;
        let text = export(&original, true).unwrap();
        let document: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(document["format"], "cooker-config");
        let restored = ConfigStore::memory();
        restored
            .replace(import_config(&text, &[]).unwrap().0, "cli", "restore", false)
            .unwrap();
        let actual = restored.load().unwrap().config;
        assert_eq!(actual.oauth_only, expected.oauth_only);
        assert_eq!(actual.for_api_key().document, expected.for_api_key().document);
        let masked = export(&restored, false).unwrap();
        restored
            .replace(import_config(&masked, &[]).unwrap().0, "cli", "masked roundtrip", false)
            .unwrap();
        assert_eq!(restored.load().unwrap().config.oauth_only, expected.oauth_only);
        assert!(
            import_config("{server: {port: 8317}}", &[]).is_ok(),
            "flow YAML remains valid input"
        );
    }
}
