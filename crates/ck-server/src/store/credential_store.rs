//! Raw credential source documents in the config database. The private, stable
//! working directory is a cache for existing provider file protocols; only
//! SQLite is durable, and these rows never enter config revisions or exports.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context as _, bail};
use ck_quota::upstream::Record;

use crate::store::config_store::{ConfigStore, State};
use crate::store::cooldowns::Backend;
use crate::store::held_login::{LoginRejected, login_render_error};

mod command;
mod files;
pub(crate) use command::CredentialCommand;
pub(crate) use files::atomic_write;
use files::{json_files, materialize, private_dir, remove};

pub struct CredentialDb {
    store: Arc<ConfigStore>,
    dir: PathBuf,
}

/// Absolute lexical identity for credential documents and their refresh locks.
/// Windows canonicalization adds a verbatim disk prefix; ordinary writers do not.
pub fn credential_path_key(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut clean = PathBuf::new();
    for component in absolute.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(prefix) if matches!(prefix.kind(), std::path::Prefix::VerbatimDisk(_)) => {
                let std::path::Prefix::VerbatimDisk(drive) = prefix.kind() else {
                    unreachable!()
                };
                clean.push(format!("{}:", char::from(drive)));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(clean.components().next_back(), Some(Component::Normal(_))) {
                    clean.pop();
                }
            }
            component => clean.push(component.as_os_str()),
        }
    }
    Ok(clean)
}

impl CredentialDb {
    /// Recreates the working copies from SQLite.
    pub fn initialize(store: Arc<ConfigStore>) -> anyhow::Result<Arc<Self>> {
        let path = store
            .path()
            .context("credential persistence requires an on-disk database")?;
        // Resolve aliases before deriving both the working path and refresh-lock identity.
        let mut dir = credential_path_key(&std::fs::canonicalize(path)?)?.into_os_string();
        dir.push(".credentials");
        let db = Arc::new(Self {
            store,
            dir: PathBuf::from(dir),
        });
        private_dir(&db.dir)?;
        let _init = ck_provider::codex_siwc_bind::lock_file(&db.dir.join(".initialize")).map_err(anyhow::Error::msg)?;
        db.materialize()?;
        Ok(db)
    }

    /// The database the documents are in.
    pub(crate) fn config_store(&self) -> Arc<ConfigStore> {
        self.store.clone()
    }

    pub fn auth_dir(&self) -> PathBuf {
        self.dir.clone()
    }

    fn name(&self, path: &Path) -> anyhow::Result<String> {
        let absolute = credential_path_key(path)?;
        let (prefix, path) = match absolute.strip_prefix(&self.dir) {
            Ok(relative) if !relative.as_os_str().is_empty() => ("local:", relative),
            _ => ("external:", absolute.as_path()),
        };
        Ok(format!(
            "{prefix}{}",
            path.to_str().context("credential path is not UTF-8")?
        ))
    }

    fn path(&self, name: &str) -> anyhow::Result<PathBuf> {
        if let Some(relative) = name.strip_prefix("local:") {
            let relative = Path::new(relative);
            anyhow::ensure!(
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|p| matches!(p, std::path::Component::Normal(_))),
                "invalid stored credential path"
            );
            return Ok(self.dir.join(relative));
        }
        if let Some(absolute) = name.strip_prefix("external:").map(Path::new)
            && absolute.is_absolute()
        {
            return Ok(absolute.to_owned());
        }
        bail!("invalid stored credential path")
    }

    pub(crate) fn retain_login(
        &self,
        documents: Vec<(PathBuf, Option<Vec<u8>>)>,
        pending: &mut Option<crate::store::config_store::Pending>,
    ) -> anyhow::Result<()> {
        let mut candidate = pending
            .as_ref()
            .map_or_else(|| self.store.current(), |p| p.state.clone())
            .as_ref()
            .clone();
        let mut names = Vec::new();
        for (path, bytes) in documents {
            let name = self.name(&path)?;
            candidate.put_document(name.clone(), bytes);
            names.push(name);
        }
        self.store.retain_grants(candidate, &names, pending)
    }

    pub(crate) fn login_sources(
        &self,
        current: &State,
    ) -> anyhow::Result<std::collections::BTreeMap<PathBuf, Option<[u8; 32]>>> {
        current
            .documents
            .iter()
            .map(|(name, doc)| {
                Ok((
                    self.path(name)?,
                    Some(crate::runtime::credential_store::sha256(&doc.bytes)),
                ))
            })
            .collect()
    }

    pub(crate) fn hydrate_login_render(&self, current: &State, root: &Path) -> anyhow::Result<()> {
        for (name, document) in &current.documents {
            let path = self.path(name)?;
            if path.parent() == Some(self.dir.as_path()) {
                materialize(
                    &root.join(path.file_name().context("invalid login source")?),
                    &document.bytes,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn render_login(
        &self,
        current: &State,
        paths: &[PathBuf],
        expected: &mut Option<std::collections::BTreeMap<PathBuf, Option<[u8; 32]>>>,
        resolved: &mut std::collections::BTreeMap<String, [u8; 32]>,
        write: &mut dyn FnMut() -> Result<(), String>,
    ) -> anyhow::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
        let destinations = paths
            .iter()
            .map(|path| Ok(self.dir.join(path.file_name().context(LoginRejected)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let sources = destinations
            .iter()
            .map(|path| {
                let hash = current
                    .documents
                    .get(&self.name(path)?)
                    .map(|doc| crate::runtime::credential_store::sha256(&doc.bytes));
                Ok((path.clone(), hash))
            })
            .collect::<anyhow::Result<std::collections::BTreeMap<_, _>>>()?;
        if let Some(expected) = expected {
            for path in &destinations {
                if let Some(Some(hash)) = expected.get(path) {
                    resolved.insert(self.name(path)?, *hash);
                }
            }
            anyhow::ensure!(
                sources
                    .iter()
                    .all(|(path, hash)| expected.get(path).copied().flatten() == *hash),
                LoginRejected
            );
        } else {
            *expected = Some(sources);
        }
        for (path, destination) in paths.iter().zip(&destinations) {
            self.store.block_grant_source(self.name(destination)?);
            if let Some(document) = current.documents.get(&self.name(destination)?) {
                materialize(path, &document.bytes)?;
            }
        }
        write().map_err(login_render_error)?;
        paths
            .iter()
            .zip(destinations)
            .map(|(path, destination)| {
                let bytes = match std::fs::read(path) {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                Ok((destination, bytes))
            })
            .collect()
    }

    /// Original source bytes from the owner's authorized immutable view.
    pub fn read(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        let state = self.store.current();
        Ok(state
            .documents
            .get(&self.name(path)?)
            .map(|document| document.bytes.as_ref().clone()))
    }

    pub fn documents(&self) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>> {
        let state = self.store.current();
        state
            .documents
            .iter()
            .map(|(name, document)| Ok((self.path(name)?, document.bytes.as_ref().clone())))
            .collect()
    }

    /// Synthesizes all canonical documents through the same parser as legacy file scans.
    pub fn scan(&self, config: &ck_config::Config) -> anyhow::Result<ck_provider::credentials::AuthScan> {
        Ok(ck_provider::credentials::scan_documents(config, self.documents()?))
    }

    /// Commits before any caller may publish the new credential. The owner gate
    /// covers candidate derivation and materialization through durable publication.
    pub fn save(&self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        self.save_checked(path, bytes, None).map(|_| ())
    }

    /// Checks the accepted source-byte hash under the owner gate before writing.
    /// `None` expects an absent document; `false` leaves SQL and memory untouched.
    pub fn save_if_current(&self, path: &Path, bytes: &[u8], expected: Option<[u8; 32]>) -> anyhow::Result<bool> {
        self.save_checked(path, bytes, Some(expected))
    }

    fn save_checked(&self, path: &Path, bytes: &[u8], expected: Option<Option<[u8; 32]>>) -> anyhow::Result<bool> {
        self.command()?.save_checked(path, bytes, expected)
    }

    /// Admission precedes runtime reload/per-ID guards. Internal persistence reuses
    /// this context instead of recursively entering the owner (including recovery).
    pub(crate) fn command(&self) -> anyhow::Result<CredentialCommand<'_>> {
        Ok(CredentialCommand {
            db: self,
            pending: self.store.writer()?,
            grant: false,
            deferred: false,
            preservation_source: None,
        })
    }

    /// Preservation only: callers have already consumed a non-repeatable grant.
    pub(crate) fn granted_command(&self) -> anyhow::Result<CredentialCommand<'_>> {
        Ok(CredentialCommand {
            db: self,
            pending: self.store.grant_writer()?,
            grant: true,
            deferred: false,
            preservation_source: None,
        })
    }

    pub(crate) fn required_source(&self, path: &Path) -> Option<Option<[u8; 32]>> {
        if !self.store.any_grant_source() {
            return None;
        }
        self.name(path).ok().and_then(|name| self.store.grant_source(&name))
    }

    /// Recovery admission for new work, without holding the owner over network I/O.
    pub(crate) fn admit_work(&self) -> anyhow::Result<()> {
        drop(self.store.writer()?);
        Ok(())
    }

    /// Hydrates canonical documents, runs provider writers, then commits
    /// their final source documents together under the owner gate. A failed
    /// write or transaction restores the unchanged canonical working documents.
    pub fn write_files<T>(&self, paths: &[PathBuf], write: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.command()?.write_files(paths, write)
    }

    /// A missing cache file does not prevent deletion and cannot resurrect the
    /// document on restart. File and SQL changes finish before acknowledgement.
    pub fn delete(&self, path: &Path) -> anyhow::Result<()> {
        self.write_files(std::slice::from_ref(&path.to_owned()), || remove(path))
    }

    /// Refresh callers invoke this under the stable document lock before spending
    /// a refresh token, restoring the owner's latest accepted source bytes first.
    pub fn restore(&self, path: &Path) -> anyhow::Result<()> {
        let _writer = self.store.writer()?;
        self.restore_from(&self.store.current(), path)
    }

    fn restore_from(&self, state: &State, path: &Path) -> anyhow::Result<()> {
        let bytes = state
            .documents
            .get(&self.name(path)?)
            .map(|document| document.bytes.as_slice());
        match bytes {
            Some(bytes) => materialize(path, bytes),
            None => remove(path),
        }
    }

    /// Rewrites every document's cache file from the accepted state, unless a document's
    /// lock is held: then nothing is written and that document's path is returned. Every
    /// refresh takes a document's lock and only then restores the document through the
    /// store writer, which this holds throughout; management holders write under `disk`,
    /// which the caller holds. A lock found free here therefore means no refresh of that
    /// document is in flight, and none can restore it before the repair ends, so each
    /// probe releases its lock at once instead of keeping one descriptor per document.
    pub(crate) fn repair_cache(&self) -> anyhow::Result<Option<PathBuf>> {
        let _writer = self.store.grant_writer()?;
        let current = self.store.current();
        let paths = current
            .documents
            .keys()
            .map(|name| self.path(name))
            .collect::<anyhow::Result<Vec<_>>>()?;
        for path in &paths {
            let lock = ck_provider::codex_siwc_bind::open_lock_file(path).map_err(anyhow::Error::msg)?;
            if !ck_provider::codex_siwc_bind::try_lock(&lock).map_err(anyhow::Error::msg)? {
                return Ok(Some(path.clone()));
            }
            ck_provider::codex_siwc_bind::unlock(&lock).map_err(anyhow::Error::msg)?;
        }
        for path in &paths {
            self.restore_from(&current, path)?;
        }
        Ok(None)
    }

    /// Recreates documents and clears abandoned cache files. Each restoration
    /// holds the owner gate through the copy; it cannot overwrite a newer save.
    pub fn materialize(&self) -> anyhow::Result<()> {
        private_dir(&self.dir)?;
        let mut paths: BTreeSet<PathBuf> = json_files(&self.dir)?.into_iter().collect();
        paths.extend(self.documents()?.into_iter().map(|(path, _)| path));
        for path in paths {
            self.restore(&path)?;
        }
        Ok(())
    }
}

impl Backend for CredentialDb {
    fn load(&self) -> Result<Vec<Record>, String> {
        self.store
            .current()
            .cooldowns
            .values()
            .map(|record| serde_json::from_str(record).map_err(|e| e.to_string()))
            .collect()
    }

    fn save(&self, records: Vec<Record>, now: SystemTime) -> Result<(), String> {
        let save = || -> anyhow::Result<()> {
            let mut pending = self.store.writer()?;
            let current = self.store.current();
            let mut candidate = current.as_ref().clone();
            candidate.cooldowns = cooldowns(records, now)?;
            self.store.accept(candidate, &mut pending)
        };
        save().map_err(|e| e.to_string())
    }
}

fn cooldowns(records: Vec<Record>, now: SystemTime) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    records
        .into_iter()
        .map(|mut record| {
            record.updated_at = Some(now);
            Ok((
                serde_json::to_string(&(&record.auth_id, &record.model))?,
                serde_json::to_string(&record)?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests;
