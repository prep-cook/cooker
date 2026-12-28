use std::time::Duration;

use super::{
    Args, Command, DiscoverArgs, FirstImport, PathBuf, config_cli, discovery, dotenv, remote_tui, run, runtime,
    tui_client_base_url,
};
use crate::login::{command_mode, online_command};
use anyhow::Context;
use cooker::{db_path, load_config};

fn scan_options(scan: DiscoverArgs) -> discovery::cli::Options {
    use discovery::cli::parse_interface_list;
    discovery::cli::Options {
        timeout: Duration::from_secs(scan.timeout.clamp(0, 3600) as u64),
        json: scan.json,
        service_type: scan.service_type,
        include: parse_interface_list(&scan.include),
        exclude: parse_interface_list(&scan.exclude),
    }
}

pub(super) fn parse_args(
    raw: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> Result<Args, clap::Error> {
    use clap::{CommandFactory as _, FromArgMatches as _, error::ErrorKind, parser::ValueSource};
    let mut command = Args::command();
    let matches = command.try_get_matches_from_mut(raw)?;
    // Config commands take the global path and management options, not the server flags.
    if let Some((subcommand, _)) = matches.subcommand() {
        let conflicting_flag = command
            .get_arguments()
            .find(|flag| {
                !flag.is_global_set() && matches.value_source(flag.get_id().as_str()) == Some(ValueSource::CommandLine)
            })
            .map(ToString::to_string);
        if let Some(flag) = conflicting_flag {
            return Err(command.error(
                ErrorKind::ArgumentConflict,
                format!("{flag} cannot be used with {subcommand}"),
            ));
        }
    }
    Args::from_arg_matches(&matches)
}

pub(super) fn cli() -> anyhow::Result<()> {
    // Parse errors, help and version exit here, before any database opens.
    let mut args = parse_args(std::env::args_os()).unwrap_or_else(|error| error.exit());
    let (login, tui_client) = client_modes(&mut args)?;
    // An explicit online command must be selected before opening any local store.
    if args.management_base_url.is_some() && login {
        return runtime(None)?.block_on(online_command(&args));
    }
    let config_file = if args.config.is_empty() {
        PathBuf::from("config.yaml")
    } else {
        PathBuf::from(&args.config)
    };
    let db = db_path(&args.db, &config_file);
    let first = if std::env::var("CK_DEPLOY").is_ok_and(|v| v == "cloud") {
        FirstImport::Cloud
    } else if args.config.is_empty() {
        FirstImport::Defaults
    } else {
        FirstImport::Required
    };
    match args.command.take() {
        Some(Command::Config { command }) => {
            return config_cli::run(&db, command, args.management_base_url.as_deref(), &args.password);
        }
        Some(Command::Discover(scan)) => {
            let options = scan_options(scan);
            std::process::exit(runtime(None)?.block_on(discovery::cli::discover(&options)));
        }
        None => {}
    }
    if tui_client {
        let base = match args.management_base_url {
            Some(base) => base,
            None => tui_client_base_url(&db, &config_file, first)?,
        };
        return runtime(None)?.block_on(remote_tui(base, args.password));
    }
    let file_log = args.log_file.is_some();
    let loaded = load_config(&db, &config_file, first);
    if file_log && let Err(error) = &loaded {
        tracing::error!("{error:#}");
    }
    let (store, config) = loaded?;
    let runtime = runtime(Some(&config))?;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    runtime.spawn(ck_server::net::heap_trim::run());
    let result = runtime.block_on(run(args, store, config));
    if file_log && let Err(error) = &result {
        tracing::error!("{error:#}");
    }
    result
}

/// Applies the working directory, `.env` and the log file, then returns whether this is a
/// login and whether it is the remote terminal UI.
fn client_modes(args: &mut Args) -> anyhow::Result<(bool, bool)> {
    // First, so .env, the default config and relative paths resolve there.
    if let Some(dir) = &args.working_dir {
        std::env::set_current_dir(dir).with_context(|| format!("change to working directory {}", dir.display()))?;
    }
    start_logging(args)?;
    if let Some(base) = &mut args.management_base_url {
        *base = base.trim().to_owned();
        anyhow::ensure!(!base.is_empty(), "invalid management URL");
    }
    let login = command_mode(args);
    let tui_client = args.tui && !args.standalone && !login;
    anyhow::ensure!(!args.standalone || args.tui, "--standalone requires --tui");
    if args.management_base_url.is_some() {
        match &args.command {
            Some(Command::Config {
                command: config_cli::Command::Import { .. },
            }) => {}
            Some(Command::Config { .. }) => anyhow::bail!("online config commands currently support import only"),
            None if tui_client || login => {}
            _ => anyhow::bail!(
                "--management-base-url requires a client operation (config import, provider login, or remote TUI)"
            ),
        }
    }
    Ok((login, tui_client))
}

fn start_logging(args: &Args) -> anyhow::Result<()> {
    use ck_server::observability::logging;

    // A scan reads no .env. Other commands load it before selecting the log filter.
    let dotenv = if matches!(&args.command, Some(Command::Discover(_))) {
        Ok(())
    } else {
        dotenv::load_from_working_dir()
    };
    logging::init();
    let open_log = || -> anyhow::Result<()> {
        if let Some(path) = &args.log_file {
            logging::set_log_file(path.clone()).context("open process log")?;
        }
        Ok(())
    };
    // The config command reports load errors to stdout; the server uses its process log.
    let config_command = matches!(&args.command, Some(Command::Config { .. }));
    if !config_command {
        open_log()?;
    }
    if let Err(error) = dotenv {
        tracing::warn!(%error, "failed to load .env file");
    }
    if config_command {
        open_log()?;
    }
    Ok(())
}
