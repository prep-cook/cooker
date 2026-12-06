// Source: prep-cook/cooker 546ca49d crates/ck-server/src/store/config_store/published.rs.
// (`impl ConfigStore` and `open`/`open_in`). Changed: `open_in` up to the store's construction
// is ck-utils' `open_workspace` (lane L2), whose working copy the store takes before
// `ConfigStore::init` and whose ownership goes to `Disk::new` after the bootstrap publication,
// as before; `Disk` and its effect functions are ck-utils'.
//! Immutable snapshots at `--db`, with a private recoverable checkpoint in OS tmp.
use super::*;
use ck_utils::config_db::{Disk, install, open_workspace, publish_bootstrap};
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
    open_in(path, create, std::env::temp_dir().join("cooker"))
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
