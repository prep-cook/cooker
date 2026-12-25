//! One command over the credential rows, under the owner's lock.

use super::*;

/// One admitted credential operation; not a second owner or an ambient context.
pub(crate) struct CredentialCommand<'a> {
    pub(super) db: &'a CredentialDb,
    pub(super) pending: crate::store::config_store::Writer<'a>,
    pub(super) grant: bool,
    pub(super) deferred: bool,
    pub(super) preservation_source: Option<PathBuf>,
}

impl CredentialCommand<'_> {
    pub(crate) fn authorize_completed_source(&mut self, path: &Path, expected: [u8; 32]) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.grant
                && self
                    .read(path)?
                    .is_some_and(|bytes| crate::runtime::credential_store::sha256(&bytes) == expected),
            "completed grant source changed"
        );
        self.preservation_source = Some(path.to_owned());
        Ok(())
    }

    pub(crate) fn preserves_source(&self, path: &Path) -> bool {
        self.grant && self.preservation_source.as_deref() == Some(path)
    }

    pub(crate) fn is_grant(&self) -> bool {
        self.grant
    }

    pub(crate) fn defer_grant_publication(&mut self) {
        self.deferred = self.grant;
    }

    pub(crate) fn resolve_grant_publication(&mut self) -> anyhow::Result<()> {
        if std::mem::take(&mut self.deferred) {
            self.db.store.resolve_grants(&mut self.pending)?;
        }
        Ok(())
    }

    pub(crate) fn restore(&self, path: &Path) -> anyhow::Result<()> {
        self.db.restore_from(&self.current(), path)
    }

    /// A provider's completed initial result enters through this explicit context;
    /// ordinary uploads and host saves still obtain command(), never grant_writer.
    pub(crate) fn write_files<T>(
        &mut self,
        paths: &[PathBuf],
        write: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let result = (|| {
            let current = self.current();
            for path in paths {
                self.db.restore_from(&current, path)?;
            }
            let value = write()?;
            let mut candidate = current.as_ref().clone();
            let mut names = Vec::with_capacity(paths.len());
            for path in paths {
                let bytes = match std::fs::read(path) {
                    Ok(bytes) => Some(bytes),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e).with_context(|| format!("read credential {}", path.display())),
                };
                let name = self.db.name(path)?;
                candidate.put_document(name.clone(), bytes);
                names.push(name);
            }
            if self.grant {
                self.db.store.accept_grants(candidate, &names, &mut self.pending)?;
            } else {
                self.db.store.accept(candidate, &mut self.pending)?;
            }
            Ok(value)
        })();
        if result.is_err() {
            for path in paths {
                let _ = self.db.restore_from(&self.db.store.current(), path);
            }
        }
        result
    }

    /// An already-rendered provider batch is retained before touching cache files.
    pub(crate) fn save_documents(&mut self, documents: &[(PathBuf, Vec<u8>)]) -> anyhow::Result<()> {
        let changes: Vec<_> = documents
            .iter()
            .map(|(path, bytes)| (path.clone(), Some(bytes.as_slice())))
            .collect();
        self.apply_documents(&changes)
    }

    /// One owner commit includes raw replacements and explicit source-fenced removals.
    pub(crate) fn apply_documents(&mut self, documents: &[(PathBuf, Option<&[u8]>)]) -> anyhow::Result<()> {
        let result = (|| {
            let mut candidate = self.current().as_ref().clone();
            let mut names = Vec::with_capacity(documents.len());
            for (path, bytes) in documents {
                let name = self.db.name(path)?;
                candidate.put_document(name.clone(), bytes.map(<[u8]>::to_vec));
                names.push(name);
            }
            let materialize_documents = || -> anyhow::Result<()> {
                for (path, bytes) in documents {
                    match bytes {
                        Some(bytes) => materialize(path, bytes)?,
                        None => match std::fs::remove_file(path) {
                            Ok(()) => {}
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error).context("remove credential cache"),
                        },
                    }
                }
                Ok(())
            };
            if self.grant {
                self.db.store.accept_grants(candidate, &names, &mut self.pending)?;
                materialize_documents()?;
            } else {
                materialize_documents()?;
                self.db.store.accept(candidate, &mut self.pending)?;
            }
            Ok(())
        })();
        if result.is_err() {
            for (path, _) in documents {
                let _ = self.db.restore_from(&self.db.store.current(), path);
            }
        }
        result
    }

    fn current(&self) -> Arc<State> {
        self.pending
            .as_ref()
            .map_or_else(|| self.db.store.current(), |pending| pending.state.clone())
    }

    pub(crate) fn read(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self
            .current()
            .documents
            .get(&self.db.name(path)?)
            .map(|document| document.bytes.as_ref().clone()))
    }

    pub(crate) fn save(&mut self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        self.save_checked(path, bytes, None).map(|_| ())
    }

    pub(crate) fn save_checked(
        &mut self,
        path: &Path,
        bytes: &[u8],
        expected: Option<Option<[u8; 32]>>,
    ) -> anyhow::Result<bool> {
        let result = (|| {
            let current = self.current();
            let name = self.db.name(path)?;
            if let Some(expected) = expected {
                let held = current
                    .documents
                    .get(&name)
                    .map(|document| <sha2::Sha256 as sha2::Digest>::digest(document.bytes.as_slice()).into());
                if held != expected {
                    return Ok(false);
                }
            }
            let mut candidate = current.as_ref().clone();
            candidate.put_document(name.clone(), Some(bytes.to_vec()));
            if self.grant {
                if self.deferred {
                    self.db.store.retain_grants(candidate, &[name], &mut self.pending)?;
                } else {
                    self.db.store.accept_grant(candidate, name, &mut self.pending)?;
                    materialize(path, bytes)?;
                }
            } else {
                materialize(path, bytes)?;
                self.db.store.accept(candidate, &mut self.pending)?;
            }
            Ok(true)
        })();
        if result.is_err() {
            // Keep admission during repair; recursively calling restore would wait
            // on our own owner gate and could replay a required projection here.
            let _ = self.db.restore_from(&self.db.store.current(), path);
        }
        result
    }
}
