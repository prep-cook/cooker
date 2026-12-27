//! The config database (ck-utils owns the named config ↔ SQLite adapter): the
//! schema, the lossless accepted [`State`] with its SQLite decoder and fresh-image encoder,
//! and the disk effects of the store — the owned private working copy ([`Disk`],
//! [`open_workspace`]) and atomic snapshot installation ([`install`], [`publish_bootstrap`]).
//!
//! The store that owns a [`State`] (its owner gate, commits, history, notifications and
//! credential documents) is ck-server's `ConfigStore`; it decides what is written and when,
//! this module only how.

mod disk;
mod passkeys;
mod schema;
mod state;

#[cfg(any(test, feature = "testing"))]
pub use disk::installation;
pub use disk::{
    AlreadyOwned, Disk, StoreConnection, Workspace, canonical_path, install, open_workspace, publish_bootstrap,
};
pub use passkeys::Passkey;
pub use schema::{
    SCHEMA, SCHEMA_VERSION, all, check_schema, configure, delete_journal, head, initialize, private_files, stored_kind,
    user_version,
};
pub use state::{Document, HistoryChange, Revision, State};
