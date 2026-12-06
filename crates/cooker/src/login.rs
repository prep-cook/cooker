use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use ck_config::Config;
use ck_server::store::credential_store::CredentialDb;

use super::{Args, management_key, tui};

async fn online_management_key(explicit: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || management_key::resolve(&explicit))
        .await
        .context("read the management key")?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuiltinCommand {
    Vertex,
    Siwc,
    Antigravity,
    Codex,
    Claude,
    Kimi,
    Xai,
    Devin,
    Meta,
}

/// Go's command priority also controls online eligibility, even with mixed flags.
pub(super) fn selected_command(args: &Args) -> Option<BuiltinCommand> {
    [
        (!args.vertex_import.is_empty(), BuiltinCommand::Vertex),
        (!args.siwc_bind.is_empty(), BuiltinCommand::Siwc),
        (args.antigravity_login, BuiltinCommand::Antigravity),
        (args.codex_login || args.codex_device_login, BuiltinCommand::Codex),
        (args.claude_login, BuiltinCommand::Claude),
        (args.kimi_login || args.kimi_ai_login, BuiltinCommand::Kimi),
        (args.xai_login, BuiltinCommand::Xai),
        (args.devin_login, BuiltinCommand::Devin),
        (args.meta_login, BuiltinCommand::Meta),
    ]
    .into_iter()
    .find_map(|(enabled, command)| enabled.then_some(command))
}

/// Go's `commandMode`: a login or import flag is set.
pub(super) fn command_mode(args: &Args) -> bool {
    selected_command(args).is_some()
}

pub(super) fn login_save(
    backend: Arc<CredentialDb>,
) -> (
    ck_provider::login_store::LoginSave,
    Arc<std::sync::Mutex<Option<String>>>,
) {
    let failure = Arc::new(std::sync::Mutex::new(None));
    let failed = failure.clone();
    let save: ck_provider::login_store::LoginSave = Arc::new(move |paths, write| {
        let committed = (|| -> anyhow::Result<()> {
            let mut paths = paths
                .iter()
                .map(|path| ck_server::store::credential_store::credential_path_key(path))
                .collect::<io::Result<Vec<_>>>()?;
            paths.sort();
            paths.dedup();
            let _locks = paths
                .iter()
                .map(|path| ck_provider::codex_siwc_bind::lock_file(path).map_err(anyhow::Error::msg))
                .collect::<anyhow::Result<Vec<_>>>()?;
            backend.write_files(&paths, || write().map_err(anyhow::Error::msg))
        })();
        committed.map_err(|error| {
            let message = format!("commit CLI credentials to SQLite: {error:#}");
            *failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.clone());
            message
        })
    });
    (save, failure)
}

/// Whether a command flag handled this invocation.
pub(super) enum Ran {
    Nothing,
    Handled,
    Login(PathBuf, &'static str),
    Imported(PathBuf),
    Bound(PathBuf),
}

pub(super) async fn command(args: &Args, config: &Config, backend: Arc<CredentialDb>) -> anyhow::Result<Ran> {
    let (save, failure) = login_save(backend);
    let result = command_inner(args, config, save).await;
    if let Some(error) = failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        anyhow::bail!(error);
    }
    let result = result?;
    report_command(&result);
    Ok(result)
}

fn report_command(result: &Ran) {
    match result {
        Ran::Login(path, provider) => {
            println!("Authentication saved to {}", path.display());
            println!("{provider} authentication successful!");
        }
        Ran::Imported(path) => println!("Vertex credentials imported: {}", path.display()),
        Ran::Bound(path) => {
            println!("SIWC credentials bound and saved to {}", path.display());
            println!("Sign in with ChatGPT authentication successful!");
        }
        _ => {}
    }
}

pub(super) fn hydrate_login_source(root: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    if path.parent() != Some(root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged target is outside private scratch",
        ));
    }
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    file.write_all(bytes)?;
    file.persist(path).map(|_| ()).map_err(|error| error.error)
}

pub(super) fn hydrate_claude_sources(
    root: &Path,
    sources: &std::collections::BTreeMap<String, tui::CredentialSource>,
) -> io::Result<()> {
    use ck_config::gostr::GoStr as _;
    // Every name from credential_file_name has this prefix; the login merges the
    // existing file of its own name.
    for (name, source) in sources
        .iter()
        .filter(|(name, _)| name.go_lower().starts_with("claude-"))
    {
        hydrate_login_source(root, &root.join(name), &source.bytes)?;
    }
    Ok(())
}

/// Resolve a caller's logical destination without consulting client filesystem state.
pub(super) fn online_siwc_target(target: &str, sources: &tui::CredentialSources) -> anyhow::Result<String> {
    let raw = target.trim();
    let supplied = Path::new(raw);
    let name = if supplied.is_absolute() {
        anyhow::ensure!(
            sources.auth_dir.is_absolute(),
            "use a managed filename on this client platform"
        );
        let path = ck_server::store::credential_store::credential_path_key(supplied)?;
        let root = ck_server::store::credential_store::credential_path_key(&sources.auth_dir)?;
        anyhow::ensure!(
            path.parent() == Some(root.as_path()),
            "SIWC target must belong to the running owner's managed directory"
        );
        path.file_name()
            .and_then(|name| name.to_str())
            .context("invalid SIWC target name")?
            .to_owned()
    } else {
        anyhow::ensure!(
            !raw.is_empty() && !raw.contains(['/', '\\', ':']),
            "SIWC needs a managed filename or an absolute owner target"
        );
        raw.to_owned()
    };
    anyhow::ensure!(
        sources.documents.contains_key(&name),
        "SIWC target is not an existing managed credential"
    );
    Ok(name)
}

/// Inspected built-in providers call this on their owned blocking writer.
pub(super) fn online_login_save(
    scratch: Arc<tempfile::TempDir>,
    client: Arc<tui::Client>,
    sources: std::collections::BTreeMap<String, tui::CredentialSource>,
    runtime: tokio::runtime::Handle,
) -> (
    ck_provider::login_store::LoginSave,
    Arc<std::sync::Mutex<Option<String>>>,
) {
    let failure = Arc::new(std::sync::Mutex::new(None));
    let failed = failure.clone();
    let source_cursor = std::sync::Mutex::new(sources);
    let operation = std::sync::Mutex::new(());
    let save: ck_provider::login_store::LoginSave = Arc::new(move |paths, write| {
        let result: Result<(), String> = (|| {
            // Own the scratch render/read/ack transaction, separately from its cursor.
            // Reject overlap/reentry rather than blocking a callback on itself.
            let _operation = match operation.try_lock() {
                Ok(permit) => permit,
                Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err("online credential writer is already running".into());
                }
            };
            let (paths, names) = staged_paths(scratch.path(), paths)?;
            let sources: std::collections::BTreeMap<_, _> = {
                let cursor = source_cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                names
                    .iter()
                    .filter_map(|name| cursor.get(name).map(|source| (name.clone(), source.clone())))
                    .collect()
            };
            // Hydrate only declared inputs before the provider's final merge/write.
            for (path, name) in paths.iter().zip(&names) {
                if let Some(source) = sources.get(name) {
                    hydrate_login_source(scratch.path(), path, &source.bytes).map_err(|e| e.to_string())?;
                }
            }
            write()?;
            let mut documents = Vec::new();
            let mut deletions = Vec::new();
            for (path, name) in paths.iter().zip(names) {
                match std::fs::read(path) {
                    Ok(bytes) => documents.push((name, bytes)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        // A declared, captured destination removed by a successful writer.
                        if sources.contains_key(&name) {
                            deletions.push(name);
                        }
                    }
                    Err(_) => return Err("read rendered credential failed".to_owned()),
                }
            }
            // FileTokenStore can deliberately skip a disabled, absent auth. There
            // is no durable effect to acknowledge when every declared path is such a no-op.
            if documents.is_empty() && deletions.is_empty() {
                return Ok(());
            }
            // The callback returns Ok only after one durable mixed-batch acknowledgement.
            runtime.block_on(async {
                if deletions.is_empty() {
                    client.save_credentials(&documents, Some(&sources)).await
                } else {
                    client
                        .apply_credential_changes(&documents, &deletions, Some(&sources))
                        .await
                }
            })?;
            advance_source_cursor(&source_cursor, documents, deletions);
            Ok(())
        })();
        if let Err(error) = &result {
            *failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.clone());
        }
        result
    });
    (save, failure)
}

fn staged_paths<'a>(scratch: &Path, paths: &'a [PathBuf]) -> Result<(Vec<&'a PathBuf>, Vec<String>), String> {
    let paths: Vec<_> = paths
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut names = Vec::with_capacity(paths.len());
    for path in &paths {
        if path.parent() != Some(scratch) {
            return Err("online credential writer escaped its private staging directory".into());
        }
        names.push(
            path.file_name()
                .and_then(|name| name.to_str())
                .ok_or("invalid staged credential name")?
                .to_owned(),
        );
    }
    Ok((paths, names))
}

fn advance_source_cursor(
    source_cursor: &std::sync::Mutex<std::collections::BTreeMap<String, tui::CredentialSource>>,
    documents: Vec<(String, Vec<u8>)>,
    deletions: Vec<String>,
) {
    // Advance only to our acknowledged bytes, never to a fresh remote read.
    // No cursor/state lock is held during rendering, HTTP or callback destruction.
    use sha2::Digest as _;
    let updates = documents
        .into_iter()
        .map(|(name, bytes)| {
            let sha256 = format!("{:x}", sha2::Sha256::digest(&bytes));
            (name, tui::CredentialSource { bytes, sha256 })
        })
        .collect::<Vec<_>>();
    let mut cursor = source_cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    cursor.extend(updates);
    for name in deletions {
        cursor.remove(&name);
    }
}

pub(super) async fn online_command(args: &Args) -> anyhow::Result<()> {
    let password = online_management_key(args.password.clone()).await?;
    let base = args
        .management_base_url
        .as_deref()
        .context("online login requires a management URL")?;
    let client = Arc::new(tui::Client::new(base, &password));
    client.credential_admission().await.map_err(anyhow::Error::msg)?;
    let mut config = if matches!(
        selected_command(args),
        Some(BuiltinCommand::Vertex | BuiltinCommand::Codex | BuiltinCommand::Claude)
    ) {
        Config::parse("")?
    } else {
        client.login_config().await.map_err(anyhow::Error::msg)?
    };
    let sources = client.credential_sources().await.map_err(anyhow::Error::msg)?;
    let scratch = Arc::new(
        tempfile::Builder::new()
            .prefix("cooker-login-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?,
    );
    let mut args = args.clone();
    let siwc_report = if selected_command(&args) == Some(BuiltinCommand::Siwc) {
        Some(prepare_siwc_input(&mut args, &sources, &scratch).await?)
    } else {
        None
    };
    let sources = if selected_command(&args) == Some(BuiltinCommand::Claude) {
        let owner = scratch.clone();
        tokio::task::spawn_blocking(move || {
            hydrate_claude_sources(owner.path(), &sources.documents)?;
            Ok::<_, io::Error>(sources)
        })
        .await
        .context("prepare private Claude alias inputs")??
    } else {
        sources
    };
    let (save, failure) = online_login_save(
        scratch.clone(),
        client,
        sources.documents,
        tokio::runtime::Handle::current(),
    );
    config.auth_dir = scratch.path().to_owned();
    let result = if selected_command(&args) == Some(BuiltinCommand::Vertex) {
        let key = args.vertex_import.clone();
        let prefix = args.vertex_import_prefix.clone();
        let owner = scratch.clone();
        tokio::task::spawn_blocking(move || Ok(import_vertex(owner.path(), &key, &prefix, &save)))
            .await
            .context("render online Vertex credentials")?
    } else {
        command_inner(&args, &config, save).await
    };
    // All renderers and save callbacks have returned. Remove staged plaintext even
    // on the typed busy-port result, before the outer CLI chooses an exit status.
    Arc::try_unwrap(scratch)
        .map_err(|_| anyhow::anyhow!("credential writer has not settled"))?
        .close()
        .context("remove private client credential staging")?;
    if let Some(error) = failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        anyhow::bail!(error);
    }
    let result = match result? {
        Ran::Imported(path) => Ran::Imported(path.file_name().context("missing rendered name")?.into()),
        Ran::Login(path, provider) => Ran::Login(path.file_name().context("missing rendered name")?.into(), provider),
        Ran::Bound(_) => Ran::Bound(siwc_report.context("missing SIWC destination")?),
        other => other,
    };
    report_command(&result);
    Ok(())
}

async fn prepare_siwc_input(
    args: &mut Args,
    sources: &tui::CredentialSources,
    scratch: &Arc<tempfile::TempDir>,
) -> anyhow::Result<PathBuf> {
    let name = online_siwc_target(&args.siwc_bind, sources)?;
    let report = PathBuf::from(args.siwc_bind.trim());
    let bytes = sources.documents.get(&name).expect("validated source").bytes.clone();
    let owner = scratch.clone();
    let path = scratch.path().join(&name);
    tokio::task::spawn_blocking(move || hydrate_login_source(owner.path(), &path, &bytes))
        .await
        .context("prepare private SIWC input")??;
    args.siwc_bind = name;
    Ok(report)
}

fn import_vertex(auth_dir: &Path, key: &str, prefix: &str, save: &ck_provider::login_store::LoginSave) -> Ran {
    match ck_provider::vertex_auth::import(auth_dir, key, prefix, Some(save)) {
        Ok(path) => Ran::Imported(path),
        Err(error) => {
            tracing::error!("{error}");
            Ran::Handled
        }
    }
}

#[derive(Debug)]
pub(super) struct CallbackPortInUse(pub(super) u16);

impl std::fmt::Display for CallbackPortInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OAuth callback port {} is already in use; free the port or choose --oauth-callback-port",
            self.0
        )
    }
}

impl std::error::Error for CallbackPortInUse {}

pub(super) fn provider_login_result<T>(
    provider: &str,
    result: Result<T, ck_provider::exec::ExecError>,
) -> anyhow::Result<T> {
    // ExecError's Display and Debug include the provider's untrusted response body.
    result.map_err(|error| anyhow::anyhow!("{provider} authentication failed (status {})", error.status))
}

/// Go's command modes, in Go's order.
async fn command_inner(args: &Args, config: &Config, save: ck_provider::login_store::LoginSave) -> anyhow::Result<Ran> {
    let command = selected_command(args);
    // Go DoVertexImport: failures are logged and the command still exits normally.
    if command == Some(BuiltinCommand::Vertex) {
        return Ok(import_vertex(
            &config.auth_dir,
            &args.vertex_import,
            &args.vertex_import_prefix,
            &save,
        ));
    }
    if command == Some(BuiltinCommand::Siwc) {
        return bind_siwc(args, config, save).await;
    }
    if command == Some(BuiltinCommand::Antigravity) {
        // Go DoAntigravityLogin: a failure is logged and the command still exits normally.
        let options = ck_provider::antigravity_auth::LoginOptions {
            no_browser: args.no_browser,
            callback_port: args.oauth_callback_port,
        };
        match ck_provider::antigravity_auth::login(&config.auth_dir, config, &options, Some(save)).await {
            Ok((path, _)) => return Ok(Ran::Login(path, "Antigravity")),
            Err(_) => tracing::error!("Antigravity authentication failed"),
        }
        return Ok(Ran::Handled);
    }
    if command == Some(BuiltinCommand::Codex) {
        return login_codex(args, config, save).await;
    }
    if command == Some(BuiltinCommand::Claude) {
        return login_claude(args, config, save).await;
    }
    if command == Some(BuiltinCommand::Kimi) {
        let provider = if args.kimi_login { "kimi" } else { "kimi-ai" };
        let display = if args.kimi_login { "Kimi" } else { "Kimi.ai" };
        let path = provider_login_result(
            display,
            ck_provider::kimi_auth::login(provider, config, args.no_browser, Some(save)).await,
        )?;
        return Ok(Ran::Login(path, display));
    }
    if command == Some(BuiltinCommand::Xai) {
        // Go DoXAILogin: a failure is logged and the command still exits normally.
        match ck_provider::xai_auth::login(config, args.no_browser, Some(save)).await {
            Ok(path) => return Ok(Ran::Login(path, "xAI")),
            Err(error) => tracing::error!(status = error.status, "xAI authentication failed"),
        }
        return Ok(Ran::Handled);
    }
    if command == Some(BuiltinCommand::Devin) {
        // Go DoDevinLogin: a failure is logged and the command still exits normally.
        return Ok(
            match ck_provider::devin_auth::login(config, args.no_browser, args.oauth_callback_port, Some(save)).await {
                Some(path) => Ran::Login(path, "Devin"),
                None => Ran::Handled,
            },
        );
    }
    if command == Some(BuiltinCommand::Meta) {
        let path = provider_login_result(
            "Meta",
            ck_provider::meta_auth::login(config, args.no_browser, Some(save)).await,
        )?;
        return Ok(Ran::Login(path, "Meta"));
    }
    Ok(Ran::Nothing)
}

async fn bind_siwc(args: &Args, config: &Config, save: ck_provider::login_store::LoginSave) -> anyhow::Result<Ran> {
    // Go DoSIWCBind: failures are reported and the command still exits normally,
    // except a busy callback port (ErrPortInUse's code 13).
    let options = ck_provider::codex_oauth::LoginOptions {
        no_browser: args.no_browser,
        callback_port: args.oauth_callback_port,
    };
    match ck_provider::codex_siwc_bind::bind(config, &args.siwc_bind, &options, Some(save)).await {
        Ok(path) => return Ok(Ran::Bound(path)),
        Err(ck_provider::codex_siwc_bind::BindError::Log(_)) => {
            tracing::error!("Sign in with ChatGPT failed before credential save")
        }
        Err(ck_provider::codex_siwc_bind::BindError::Print(_)) => {
            println!("Sign in with ChatGPT authentication or credential save failed")
        }
        Err(ck_provider::codex_siwc_bind::BindError::PortInUse) => {
            let port = if options.callback_port == 0 {
                ck_provider::codex_siwc_bind::CALLBACK_PORT
            } else {
                options.callback_port
            };
            return Err(CallbackPortInUse(port).into());
        }
    }
    Ok(Ran::Handled)
}

async fn login_codex(args: &Args, config: &Config, save: ck_provider::login_store::LoginSave) -> anyhow::Result<Ran> {
    let options = ck_provider::codex_oauth::LoginOptions {
        no_browser: args.no_browser,
        callback_port: match args.oauth_callback_port {
            0 => ck_provider::codex_oauth::DEFAULT_CALLBACK_PORT,
            port => port,
        },
    };
    let path = if args.codex_login {
        provider_login_result(
            "Codex",
            ck_provider::codex_oauth::login(&config.auth_dir, &options, Some(save)).await,
        )?
    } else {
        provider_login_result(
            "Codex",
            ck_provider::codex_oauth::device_login(&config.auth_dir, &options, Some(save)).await,
        )?
    };
    Ok(Ran::Login(path, "Codex"))
}

async fn login_claude(args: &Args, config: &Config, save: ck_provider::login_store::LoginSave) -> anyhow::Result<Ran> {
    let options = ck_provider::claude_login::LoginOptions {
        no_browser: args.no_browser,
        callback_port: match args.oauth_callback_port {
            0 => ck_provider::claude_login::DEFAULT_CALLBACK_PORT,
            port => port,
        },
    };
    let error = match ck_provider::claude_login::login(&config.auth_dir, &options, Some(save)).await {
        Ok(path) => return Ok(Ran::Login(path, "Claude")),
        Err(error) => error,
    };
    let message = String::from_utf8_lossy(&error.body).into_owned();
    // DoClaudeLogin: a busy callback port exits with ErrPortInUse's code 13.
    if message.starts_with(ck_provider::claude_login::PORT_IN_USE) {
        return Err(CallbackPortInUse(options.callback_port).into());
    }
    println!("Claude authentication failed (status {})", error.status);
    Ok(Ran::Handled)
}
