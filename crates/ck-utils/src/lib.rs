//! Technical storage adapters (design §4, §11). The only adapter so far is [`JsonFile`]: one
//! private JSON file in an explicit directory, owned by one process through a stable lock
//! file, replaced whole and durably on every save. It decides nothing about what is saved.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

pub mod config_db;
pub mod cooldown;
mod fs;

/// Another process or command already owns the file.
#[derive(Debug)]
pub struct AlreadyOwned(pub PathBuf);

impl std::fmt::Display for AlreadyOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is already owned by another process", self.0.display())
    }
}

impl std::error::Error for AlreadyOwned {}

/// One owned JSON file: `<directory>/<name>`, with the lock `<directory>/<name>.lock`.
#[derive(Debug)]
pub struct JsonFile {
    directory: PathBuf,
    target: PathBuf,
    stem: String,
    lock: File,
}

impl JsonFile {
    /// Creates `directory` (mode 0700) if needed, refuses one that is not a directory owned
    /// by this user, and takes the lock. Never blocks: a held lock is [`AlreadyOwned`]
    /// (`io::ErrorKind::ResourceBusy`).
    pub fn open(directory: &Path, name: &str) -> io::Result<JsonFile> {
        let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, why.to_owned());
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(invalid("the JSON file name must be a plain file name"));
        }
        if let Some(parent) = directory.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        private_dir(directory, "JSON directory")?;
        let directory = std::fs::canonicalize(directory)?;
        let target = directory.join(name);
        // The lock never moves and is never unlinked: every contender opens the same inode
        // (546ca49d published.rs `ownership`).
        let lock = open_lock_file(&directory.join(format!("{name}.lock")), "JSON lock file")?;
        if !try_lock(&lock)? {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, AlreadyOwned(target)));
        }
        let stem = name.split('.').next().unwrap_or(name).to_owned();
        Ok(JsonFile {
            directory,
            target,
            stem,
            lock,
        })
    }

    /// The JSON file's path.
    pub fn path(&self) -> &Path {
        &self.target
    }

    /// The last saved value; `None` when no file exists yet. A file that does not decode is
    /// `InvalidData`. The opened descriptor must be a regular file of this user that nobody
    /// else can access; a symlink is refused and a FIFO or device never blocks the open.
    pub fn load<T: DeserializeOwned>(&self) -> io::Result<Option<T>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // O_NONBLOCK: opening a FIFO for reading would otherwise wait for a writer. The
            // checks below run on the opened descriptor, not on the path, so nothing can be
            // swapped in between.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = match options.open(&self.target) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || !owned(&metadata) || !private(&metadata) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unsafe JSON file"));
        }
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut file, &mut bytes)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Encodes `value` and replaces the file: private temporary file, `sync_all`, rename in
    /// the same directory, directory sync. Any failure is returned; after a failed directory
    /// sync the new contents may or may not be durable.
    pub fn save<T: Serialize>(&self, value: &T) -> io::Result<()> {
        let bytes = serde_json::to_vec(value).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let temporary = self
            .directory
            .join(format!(".{}-{}.tmp", self.stem, uuid::Uuid::new_v4()));
        // 546ca49d published.rs `install`, with JSON bytes instead of a database snapshot.
        let result = (|| {
            let mut file = private_file(&temporary, "temporary JSON file")?;
            effects::step(Stage::Write, || io::Write::write_all(&mut file, &bytes))?;
            effects::step(Stage::SyncFile, || file.sync_all())?;
            effects::step(Stage::Rename, || std::fs::rename(&temporary, &self.target))?;
            effects::step(Stage::SyncDirectory, || File::open(&self.directory)?.sync_all())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
}

/// Test-only access to the real JSON save stages, scoped to a single save on
/// the calling thread (including quota's blocking writer thread).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod json_save_fixture {
    use super::effects;

    pub use effects::Stage;

    pub fn fail_at<T>(stage: Stage, save: impl FnOnce() -> T) -> T {
        effects::with_failure(stage, save)
    }
}

impl Drop for JsonFile {
    fn drop(&mut self) {
        // A child forked meanwhile shares the open file description until it execs; release
        // the lock itself so a successor never waits for that child (546ca49d `Disk::drop`).
        let _ = unlock(&self.lock);
    }
}

use effects::Stage;
use fs::{open_lock_file, owned, private, private_dir, private_file, try_lock, unlock};

/// The durable steps of a save, each recorded and failable in this crate's tests (the
/// `installation_effects` stages of 546ca49d's `published.rs`).
mod effects {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Stage {
        Write,
        SyncFile,
        Rename,
        SyncDirectory,
    }

    #[cfg(any(test, feature = "testing"))]
    thread_local! {
        static FAIL: std::cell::Cell<Option<Stage>> = const { std::cell::Cell::new(None) };
    }

    #[cfg(test)]
    thread_local! {
        static EVENTS: std::cell::RefCell<Vec<Stage>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[cfg(feature = "testing")]
    pub(super) fn with_failure<T>(stage: Stage, save: impl FnOnce() -> T) -> T {
        struct Reset(Option<Stage>);
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL.with(|fail| fail.set(self.0));
            }
        }
        let _reset = Reset(FAIL.with(|fail| fail.replace(Some(stage))));
        save()
    }

    /// Runs a durable step, unless the calling test injected a failure there.
    pub(crate) fn step<T>(stage: Stage, op: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
        #[cfg(test)]
        EVENTS.with(|events| events.borrow_mut().push(stage));
        #[cfg(any(test, feature = "testing"))]
        if FAIL.with(|fail| fail.get()) == Some(stage) {
            return Err(std::io::Error::other(format!("injected {stage:?} failure")));
        }
        let _ = stage;
        op()
    }

    #[cfg(test)]
    pub(crate) fn take() -> Vec<Stage> {
        EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut()))
    }

    #[cfg(test)]
    pub(crate) fn fail_at(stage: Stage) {
        FAIL.with(|fail| fail.set(Some(stage)));
    }

    #[cfg(test)]
    pub(crate) fn fail_at_none() {
        FAIL.with(|fail| fail.set(None));
    }
}

#[cfg(test)]
mod tests;
