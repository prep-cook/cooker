// Source: prep-cook/cooker 546ca49d crates/ck-server/src/store/config_store/published.rs
// (`Disk` and its `Drop`, `open_in` up to the store's construction, and the effect functions
// `canonical_path`..`owned`) and crates/ck-server/src/store/config_store.rs (`StoreConnection`,
// :61-89). `impl ConfigStore` (`persist`, `publish`, `working_directory`) stays with the store
// in ck-server. `private_dir`, `private_file`, `owned` and the ownership lock are this crate's
// shared `fs` functions (546ca49d took the lock from crates/ck-exec/src/codex_siwc_bind.rs).
//! Immutable snapshots at `--db`, with a private recoverable checkpoint in OS tmp.
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{MutexGuard, PoisonError};

use anyhow::{Context as _, bail};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::schema::{check_schema, configure, delete_journal, private_files, user_version};
use crate::fs::{owned, private_file, try_lock, unlock};

// A store owns the working directory even while no SQLite connection is open.
pub struct Disk {
    directory: PathBuf,
    unresolved: AtomicBool,
    // Exclusive ownership already keeps other processes out of this workspace;
    // in process, an open working connection must not see its inode replaced.
    storage: std::sync::Mutex<()>,
    // Released only after Drop has finished checkpoint/workspace cleanup.
    _ownership: File,
}

/// A connection to the store's database: the in-memory one, or the working copy on disk
/// while the checkpoint may not be replaced.
pub enum StoreConnection<'a> {
    Memory(MutexGuard<'a, Connection>),
    Disk {
        conn: Connection,
        // The live connection closes before the checkpoint may be replaced.
        _storage: MutexGuard<'a, ()>,
    },
}

impl std::ops::Deref for StoreConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            Self::Memory(conn) => conn,
            Self::Disk { conn, .. } => conn,
        }
    }
}

impl std::ops::DerefMut for StoreConnection<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        match self {
            Self::Memory(conn) => conn,
            Self::Disk { conn, .. } => conn,
        }
    }
}

impl Disk {
    /// The working directory of an opened [`Workspace`], owned from here on: dropping the
    /// `Disk` removes it (unless recovery is unresolved) and releases the ownership guard.
    pub fn new(workspace: Workspace) -> Disk {
        Disk {
            directory: workspace.directory,
            unresolved: AtomicBool::new(false),
            storage: std::sync::Mutex::new(()),
            _ownership: workspace.ownership,
        }
    }

    pub fn recovery(&self, unresolved: bool) {
        self.unresolved.store(unresolved, Ordering::Release);
    }

    /// The private working directory (holds `live.db`, the recovery checkpoint).
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The storage gate: held while a working connection is open or the checkpoint is replaced.
    pub fn storage(&self) -> MutexGuard<'_, ()> {
        self.storage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn connection(&self, _writing: bool) -> anyhow::Result<StoreConnection<'_>> {
        // Publication never replaces the checkpoint while this connection is open.
        let storage = self.storage();
        let path = self.directory.join("live.db");
        let metadata = std::fs::symlink_metadata(&path)?;
        anyhow::ensure!(metadata.is_file() && owned(&metadata), "unsafe temporary database file");
        // Recovery/seeding belongs to startup or the validated copy above, never
        // silently create a blank database after a failed ordinary reopen.
        let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        configure(&conn, true)?;
        Ok(StoreConnection::Disk {
            conn,
            _storage: storage,
        })
    }
}

/// An owned, recovered working directory of the database at `path` ([`open_workspace`]).
/// Hand it to [`Disk::new`] once the store built on the working copy has published its
/// bootstrap snapshot ([`publish_bootstrap`]); until then, dropping it keeps the directory.
pub struct Workspace {
    /// The canonical database path.
    pub path: PathBuf,
    directory: PathBuf,
    ownership: File,
}

/// 546ca49d `open_in` up to `ConfigStore::init`: takes ownership of `path`, resumes the
/// private working copy under `root` or imports `path` into a fresh one. Returns the
/// workspace and the connection to its working copy, `live.db`.
pub fn open_workspace(path: &Path, create: bool, root: PathBuf) -> anyhow::Result<(Workspace, Connection)> {
    let path = canonical_path(path, create)?;
    // The native guard is the only cross-process exclusion: no shared SQL
    // coordinator spans the databases of one temporary namespace.
    let ownership = ownership(&path)?;
    private_dir(&root)?;
    let directory = root.join(path_hash(&path));
    // Other namespaces may contain valid unacknowledged grants. Only their own
    // resumed owner can decide that recovery is settled and clean them up.
    private_dir(&directory)?;
    // The native guard already proves exclusive ownership; PID markers can be stale.
    let live = directory.join("live.db");
    let existing = match std::fs::metadata(&live) {
        Ok(metadata) if metadata.len() > 0 => match open_live(&live) {
            Ok(conn) => {
                // An unsupported schema is not permission to discard its data.
                if user_version(&conn)? == 0 {
                    None
                } else {
                    check_schema(&conn)?;
                    let tables: i64 = conn.query_row(
                        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ('resource', 'revision', 'change')",
                        [], |row| row.get(0),
                    )?;
                    (tables == 3).then_some(conn)
                }
            }
            Err(error) if corrupt(&error) => None,
            Err(error) => return Err(error).context("resume temporary config database"),
        },
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let conn = match existing {
        Some(conn) => conn,
        None => {
            if live.exists() {
                // A broken working copy is disposable only when no process owns it.
                std::fs::remove_dir_all(&directory)?;
                private_dir(&directory)?;
            }
            if path.exists() && std::fs::metadata(&path)?.len() > 0 {
                // Read-only and first: a database this build rejects keeps its bytes, mode, journal
                // mode and companion files.
                {
                    let probe = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    check_schema(&probe)?;
                }
                private_files(&path)?;
                let source = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                delete_journal(&source).context("close WAL users before importing this database")?;
                let file = private_file(&live, "temporary database file")?;
                source.execute(
                    "VACUUM INTO ?1",
                    [live.to_str().context("temporary database path must be UTF-8")?],
                )?;
                file.sync_all()?;
            } else if !create {
                bail!("config database {} does not exist or is empty", path.display());
            }
            open_live(&live)?
        }
    };
    Ok((
        Workspace {
            path,
            directory,
            ownership,
        },
        conn,
    ))
}

fn canonical_path(path: &Path, create: bool) -> anyhow::Result<PathBuf> {
    if path.exists() {
        return std::fs::canonicalize(path).context("resolve config database path");
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if create {
        std::fs::create_dir_all(parent)?;
    }
    let parent = std::fs::canonicalize(parent)?;
    Ok(parent.join(path.file_name().context("config database needs a file name")?))
}

fn ownership(path: &Path) -> anyhow::Result<File> {
    #[cfg(not(any(unix, windows)))]
    bail!(
        "exclusive configuration ownership is unsupported for {}",
        path.display()
    );
    #[cfg(any(unix, windows))]
    {
        // Independent of TMPDIR/working roots and atomic replacements of the DB.
        // This generated lock is never a backup input and must never be unlinked
        // during workspace cleanup: contenders must keep the same lock inode.
        let directory = path
            .parent()
            .context("config database needs a parent")?
            .join(".cooker-owners");
        private_dir(&directory)?;
        // Use the native name so filesystem case aliases share the same lock.
        let mut lock = directory
            .join(path.file_name().context("config database needs a file name")?)
            .into_os_string();
        lock.push(".lock");
        // The owner check of 546ca49d (`metadata.is_file() && owned(..)`) is in `open_lock_file`.
        let file = crate::fs::open_lock_file(Path::new(&lock), "configuration ownership guard")
            .context("open configuration ownership guard")?;
        if !try_lock(&file).context("failed to acquire credential lock")? {
            return Err(AlreadyOwned(path.to_owned()).into());
        }
        Ok(file)
    }
}

/// Another service or offline command owns the selected database.
#[derive(Debug)]
pub struct AlreadyOwned(PathBuf);

impl std::fmt::Display for AlreadyOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "config database {} is already owned; use the authenticated management API for online changes",
            self.0.display()
        )
    }
}

impl std::error::Error for AlreadyOwned {}

fn path_hash(path: &Path) -> String {
    Sha256::digest(path.as_os_str().as_encoded_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn open_live(path: &Path) -> anyhow::Result<Connection> {
    let conn = open_database(path)?;
    delete_journal(&conn)?;
    let integrity: String = conn.pragma_query_value(None, "quick_check", |row| row.get(0))?;
    anyhow::ensure!(
        integrity == "ok",
        "temporary config database failed its integrity check"
    );
    Ok(conn)
}

fn corrupt(error: &anyhow::Error) -> bool {
    error.downcast_ref::<rusqlite::Error>().is_some_and(|error| {
        matches!(error, rusqlite::Error::SqliteFailure(code, _) if matches!(code.code,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase))
    }) || error.to_string() == "temporary config database failed its integrity check"
}

/// Publishes the bootstrap snapshot of `conn` at `destination`.
pub fn publish_bootstrap(conn: &Connection, destination: &Path) -> anyhow::Result<()> {
    install(
        destination,
        |temporary| {
            conn.execute(
                "VACUUM INTO ?1",
                [temporary.to_str().context("snapshot directory must be UTF-8")?],
            )?;
            Ok(())
        },
        || {},
    )?;
    Ok(())
}

/// Builds a fresh private file beside `destination` with `build`, syncs it and replaces
/// `destination` atomically, then syncs the directory. `replaced` runs once the old name
/// may be gone (recovery is then needed if a later step fails). Returns the open file.
pub fn install(
    destination: &Path,
    build: impl FnOnce(&Path) -> anyhow::Result<()>,
    replaced: impl FnOnce(),
) -> anyhow::Result<File> {
    let temporary = destination.with_file_name(format!(".cooker-snapshot-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let file = private_file(&temporary, "temporary database file")?;
        build(&temporary)?;
        file.sync_all()?;
        #[cfg(any(test, feature = "testing"))]
        installation::run(destination, installation::Stage::BeforeReplace)?;
        let replacement = replace(&temporary, destination);
        // A write-through rename can report a metadata-flush error after moving
        // the file. The vanished construction name still requires recovery.
        if replacement.is_ok() || !temporary.try_exists()? {
            replaced();
        }
        replacement.context("publish config database snapshot")?;
        #[cfg(any(test, feature = "testing"))]
        installation::run(destination, installation::Stage::AfterReplace)?;
        #[cfg(unix)]
        sync_directory(destination.parent().expect("canonical database parent"))?;
        Ok(file)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(unix)]
fn replace(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(not(unix))]
fn replace(_source: &Path, _destination: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "durable snapshot replacement is unsupported on this platform",
    ))
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    crate::fs::private_dir(path, "temporary database directory")
}

fn open_database(path: &Path) -> anyhow::Result<Connection> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => anyhow::ensure!(metadata.is_file() && owned(&metadata), "unsafe temporary database file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Do not open/close an extra File on an active SQLite inode: POSIX close
    // would cancel this process's SQLite locks. The private parent protects a
    // newly created file until chmod, before it contains any credential data.
    let conn = Connection::open(path)?;
    private_files(path)?;
    Ok(conn)
}

impl Drop for Disk {
    fn drop(&mut self) {
        let release = || -> anyhow::Result<()> {
            if self.unresolved.load(Ordering::Acquire) {
                bail!("publication recovery is unresolved; temporary checkpoint retained");
            }
            std::fs::remove_dir_all(&self.directory)?;
            Ok(())
        };
        if let Err(error) = release() {
            tracing::warn!(%error, "could not clean up temporary configuration database");
        }
        // Only after cleanup. A child forked meanwhile shares the guard until it
        // execs; release the lock itself so a successor never waits for that child.
        if let Err(error) = unlock(&self._ownership) {
            tracing::warn!(%error, "could not release the configuration ownership guard");
        }
    }
}

/// 546ca49d `crate::testing::installation_effects` for the two publication stages: one-shot,
/// destination-scoped faults or barriers that store tests install. Without an installed
/// effect, a stage does nothing. Test builds only (`testing` feature for other crates' tests).
#[cfg(any(test, feature = "testing"))]
pub mod installation {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    #[derive(Clone, Copy, Hash, PartialEq, Eq)]
    pub enum Stage {
        BeforeReplace,
        AfterReplace,
    }

    type Effect = Box<dyn FnOnce() -> std::io::Result<()> + Send>;
    type Key = (PathBuf, Stage);

    fn effects() -> &'static Mutex<HashMap<Key, Effect>> {
        static EFFECTS: OnceLock<Mutex<HashMap<Key, Effect>>> = OnceLock::new();
        EFFECTS.get_or_init(Mutex::default)
    }

    /// Removes the effect when dropped, run or not.
    pub struct Guard(Key);

    impl Drop for Guard {
        fn drop(&mut self) {
            let removed = effects().lock().unwrap().remove(&self.0);
            drop(removed);
        }
    }

    /// Installs `effect` to run once when `path` reaches `stage`.
    pub fn once(path: &Path, stage: Stage, effect: impl FnOnce() -> std::io::Result<()> + Send + 'static) -> Guard {
        let key = (path.to_owned(), stage);
        assert!(
            effects()
                .lock()
                .unwrap()
                .insert(key.clone(), Box::new(effect))
                .is_none()
        );
        Guard(key)
    }

    pub(crate) fn run(path: &Path, stage: Stage) -> std::io::Result<()> {
        let effect = effects().lock().unwrap().remove(&(path.to_owned(), stage));
        if let Some(effect) = effect {
            effect()?;
        }
        Ok(())
    }
}
