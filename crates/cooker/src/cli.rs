use std::time::Duration;

use super::{
    Args, Command, DiscoverArgs, FirstImport, Path, PathBuf, Quota, config_cli, discovery, dotenv, remote_tui, run,
    runtime, tui_client_base_url,
};
use crate::login::{command_mode, online_command};
use anyhow::Context;
use clap::Parser;
use cooker::{db_path, load_config};

fn csv_flags(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|v| discovery::cli::parse_interface_list(std::slice::from_ref(v)))
        .collect()
}

fn discover_options(
    timeout: i64,
    json: bool,
    service_type: String,
    config: &str,
    cli: (Vec<String>, Vec<String>),
) -> discovery::cli::Options {
    // CLI filters replace the file's, as in Go, so only an unfiltered scan needs them.
    let file = if cli.0.is_empty() && cli.1.is_empty() {
        discovery::cli::load_scan_filters(config).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1)
        })
    } else {
        Default::default()
    };
    let (include, exclude) = discovery::cli::resolve_filters(cli, file);
    discovery::cli::Options {
        timeout: Duration::from_secs(timeout.clamp(0, 3600) as u64),
        json,
        service_type,
        include,
        exclude,
    }
}

pub(super) fn parse_args(
    raw: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> Result<Args, clap::Error> {
    use clap::{CommandFactory as _, FromArgMatches as _, error::ErrorKind, parser::ValueSource};
    let mut command = Args::command();
    let matches = command.try_get_matches_from_mut(raw)?;
    // Config and quota take the global path and management options, not the server flags.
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
    let raw: Vec<String> = std::env::args().collect();
    if raw.get(1).map(String::as_str) == Some("discover") {
        let args = DiscoverArgs::parse_from(raw.into_iter().skip(1));
        let cli = (csv_flags(&args.include), csv_flags(&args.exclude));
        let opts = discover_options(args.timeout, args.json, args.service_type, &args.config, cli);
        std::process::exit(runtime(None)?.block_on(discovery::cli::discover(&opts)));
    }
    // Parse errors, help and version exit here, before any database opens.
    let mut args = parse_args(raw).unwrap_or_else(|error| error.exit());
    let ClientModes {
        login,
        tui_client,
        discover_mode,
    } = client_modes(&mut args)?;
    // An explicit online command must be selected before opening any local store.
    if args.management_base_url.is_some() && login && !discover_mode {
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
        Some(Command::Quota { command }) => {
            anyhow::ensure!(
                args.management_base_url.is_none() && args.password.is_empty(),
                "management options require config import, provider login, TUI or serve"
            );
            return run_quota(command, &db, &config_file, first);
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
    if discover_mode {
        return discover_from_flags(&args);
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

fn run_quota(command: Quota, db: &Path, config_file: &Path, first: FirstImport) -> anyhow::Result<()> {
    use ck_quota::Update;

    let (reference, amount, path) = match command {
        Quota::Init { reference, tokens } => {
            let (_owner, config) = load_config(db, config_file, first)?;
            let path = cooker::quota_init(&config, &reference, tokens)?;
            (reference, format!("created with {tokens} tokens"), path)
        }
        Quota::TopUp(args) => {
            let path = cooker::quota_update(db, config_file, &args.reference, Update::TopUp(args.tokens))?;
            (args.reference, format!("topped up by {} tokens", args.tokens), path)
        }
        Quota::Reset(args) => {
            let path = cooker::quota_update(db, config_file, &args.reference, Update::Reset(args.tokens))?;
            (args.reference, format!("reset to {} tokens", args.tokens), path)
        }
    };
    println!("cooker: quota record {reference} {amount} in {}", path.display());
    Ok(())
}

struct ClientModes {
    login: bool,
    tui_client: bool,
    discover_mode: bool,
}

fn client_modes(args: &mut Args) -> anyhow::Result<ClientModes> {
    // First, so .env, the default config and relative paths resolve there.
    if let Some(dir) = &args.working_dir {
        std::env::set_current_dir(dir).with_context(|| format!("change to working directory {}", dir.display()))?;
    }
    let config_command = matches!(&args.command, Some(Command::Config { .. }));
    if config_command {
        dotenv::load_from_working_dir();
    }
    // Next, relative to that directory, so every line from here on reaches the file:
    // sizing the runtime can warn.
    if let Some(path) = &args.log_file {
        ck_server::observability::logging::set_log_file(path.clone()).context("open process log")?;
    }
    // Discovery does not read .env.
    let discover_mode = args.discover || args.discover_json;
    // Before the runtime starts: setting variables is only sound single-threaded.
    if !discover_mode && !config_command {
        dotenv::load_from_working_dir();
    }
    if let Some(base) = &mut args.management_base_url {
        *base = base.trim().to_owned();
        anyhow::ensure!(!base.is_empty(), "invalid management URL");
    }
    let login = command_mode(args);
    let tui_client = args.tui && !args.standalone && !login && !discover_mode;
    anyhow::ensure!(!args.standalone || args.tui, "--standalone requires --tui");
    if args.management_base_url.is_some() {
        match &args.command {
            Some(Command::Config {
                command: config_cli::Command::Import { .. },
            }) => {}
            Some(Command::Config { .. }) => anyhow::bail!("online config commands currently support import only"),
            None if tui_client || (login && !discover_mode) => {}
            _ => anyhow::bail!(
                "--management-base-url requires a client operation (config import, provider login, or remote TUI)"
            ),
        }
    }
    Ok(ClientModes {
        login,
        tui_client,
        discover_mode,
    })
}

fn discover_from_flags(args: &Args) -> anyhow::Result<()> {
    let cli = (csv_flags(&args.discover_include), csv_flags(&args.discover_exclude));
    let opts = discover_options(
        args.discover_timeout,
        args.discover_json,
        args.discover_service_type.clone(),
        &args.config,
        cli,
    );
    std::process::exit(runtime(None)?.block_on(discovery::cli::discover(&opts)));
}
