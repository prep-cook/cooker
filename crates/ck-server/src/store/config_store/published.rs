// `open_workspace`, `Disk` and its effect functions are ck-utils'. The store takes the
// workspace's working copy before `ConfigStore::init`, and `Disk::new` takes the workspace
// after the bootstrap publication.
//! Immutable snapshots at `--db`, with a private recoverable checkpoint beside it.
use super::*;
use anyhow::Context as _;
use ck_utils::config_db::{Disk, canonical_path, install, open_workspace, publish_bootstrap};
use std::fs::OpenOptions;

impl ConfigStore {
    #[cfg(test)]
    pub(crate) fn working_directory(&self) -> Option<&Path> {
        self.disk.as_ref().map(|disk| disk.directory())
    }

    pub(super) fn persist(
        &self,
        retained: &state::Pending,
        pending: &mut Option<state::Pending>,
    ) -> anyhow::Result<()> {
        let state = &retained.state;
        let Some(disk) = &self.disk else { return Ok(()) };
        // Replace the checkpoint without ever opening the old one in SQLite.
        let _storage = disk.storage();
        let mut image = install(
            &disk.directory().join("live.db"),
            |temporary| state.encode(temporary),
            || {
                *pending = Some(retained.clone());
                disk.recovery(true);
            },
        )?;
        if let Some(path) = &self.path {
            // This handle contains only the newly encoded immutable bytes, not a
            // reopened live SQL database. Readers of older inodes remain valid.
            install(
                path,
                |temporary| {
                    std::io::copy(&mut image, &mut OpenOptions::new().write(true).open(temporary)?)?;
                    Ok(())
                },
                || {},
            )?;
            #[cfg(test)]
            crate::testing::publication_effects::installed(path);
        }
        Ok(())
    }

    pub(crate) fn publish(&self, state: &State) -> anyhow::Result<()> {
        if let Some(path) = &self.path {
            install(path, |temporary| state.encode(temporary), || {})?;
        }
        Ok(())
    }
}

pub(super) fn open(path: &Path, create: bool) -> anyhow::Result<ConfigStore> {
    // Beside the database: another local user can take any fixed name in a shared directory
    // first, and that would stop the start. Named from the same path as the ownership lock,
    // which also resolves the links above a database that does not exist yet.
    let database = canonical_path(path, create)?;
    let directory = database.parent().context("config database needs a parent")?;
    open_in(path, create, directory.join(".cooker-work"))
}

pub(super) fn open_in(path: &Path, create: bool, root: PathBuf) -> anyhow::Result<ConfigStore> {
    let (workspace, conn) = open_workspace(path, create, root)?;
    let path = workspace.path.clone();
    let mut store = ConfigStore::init(conn, Some(path.clone()), create)?;
    // Includes recovery of a committed live transaction whose earlier publication
    // failed. Readiness is never acknowledged before the snapshot catches up.
    // Ordinary publications below encode the canonical State, not this connection.
    publish_bootstrap(&*store.conn()?, &path)?;
    store.disk = Some(Disk::new(workspace));
    // The runtime retains only paths/lifetime ownership, not a SQLite connection.
    drop(store.conn.take());
    Ok(store)
}
