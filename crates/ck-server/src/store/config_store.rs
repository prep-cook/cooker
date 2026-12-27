// The schema, `State` with its codec, `Revision`, `StoreConnection` and the disk effects are
// ck-utils' `config_db`, and `resources` is ck-config's; this store keeps the owner gate,
// commits, history, notifications and the orchestration of the credential documents.
//! The config store: every setting, provider key, client key and model router as one
//! row of a SQLite database, written in transactions that each make one
//! numbered revision. The runtime reads the [`Config`] the rows compile to
//! ([`resources::config`]).
//!
//! Disk connections exist only for storage operations; accepted business state
//! lives in immutable memory snapshots. One owner gate serializes domain mutations.
//! A fresh complete image replaces the private checkpoint and published file;
//! neither destination is an input to normal encoding.
//! Each completed write publishes an immutable, standalone snapshot at `--db`.
//! The private recovery checkpoint lives beside `--db`. History redacts secrets;
//! logical deletion does not promise physical disk erasure.

mod commit;
mod db;
mod history;
mod key_usage;
mod notifications;
mod passkeys;
mod published;
mod state;
mod usage_days;

pub use ck_config::resources;

#[cfg(test)]
use ck_utils::config_db::head;
use history::{sensitive_texts, shown_change};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

pub(crate) use ck_utils::config_db::State;
pub(crate) use state::{Pending, Writer};

use ck_config::Config;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

pub use ck_utils::config_db::{AlreadyOwned, Passkey, Revision, StoreConnection};
pub use notifications::{ConfigurationChange, ConfigurationSubscription, ConfigurationView};
pub use passkeys::{MAX_PASSKEYS, NewPasskey};
pub use resources::{Fault, Kind, Resource};

pub struct ConfigStore {
    state: RwLock<Arc<State>>,
    writer: Mutex<Option<state::Pending>>,
    // Owner-derived dispatch fence: a consumed grant requires these source bytes.
    grant_sources: RwLock<BTreeMap<String, Option<[u8; 32]>>>,
    held_logins: Mutex<Vec<crate::store::held_login::HeldLogin>>,
    held_login_sources: RwLock<std::collections::BTreeSet<String>>,
    rejected_login_sources: RwLock<BTreeMap<String, [u8; 32]>>,
    // Transient dispatch upgrades are released by Writer, after admission unlocks.
    admission_pins: Mutex<Vec<Arc<dyn std::any::Any + Send + Sync>>>,
    subscriptions: Arc<Mutex<notifications::Subscriptions>>,
    // Only in-memory stores retain a connection: closing it would discard their state.
    conn: Option<Mutex<Connection>>,
    path: Option<PathBuf>,
    disk: Option<ck_utils::config_db::Disk>,
}

#[derive(Debug, Clone)]
pub enum Precondition {
    Revision(u64),
    AnyRevision(Vec<u64>),
    Exists,
}

/// One write: an operation on one resource, or on the document at a path.
#[derive(Clone, Deserialize, Serialize, ToSchema)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
#[schema(as = ConfigOperation)]
pub enum Op {
    /// Requires a resource to be at one of `revisions`; writes nothing.
    Check {
        /// Kind of the resource.
        kind: String,
        /// Name within its kind.
        id: String,
        /// The revisions accepted; without it the resource only has to exist.
        revisions: Option<Vec<u64>>,
    },
    /// Creates or replaces a resource. `if_rev` requires its current revision,
    /// `if_absent` that it does not exist. A new list entry without `ord` goes last.
    Put {
        /// Kind of the resource.
        kind: String,
        /// Name within its kind.
        id: String,
        /// The settings of the resource.
        #[schema(value_type = serde_json::Value)]
        spec: Json,
        /// Position in the list.
        #[serde(default)]
        ord: Option<i64>,
        /// Free text of the operator.
        #[serde(default)]
        description: Option<String>,
        /// The revision the resource has to have.
        #[serde(default)]
        if_rev: Option<u64>,
        /// The resource must not exist.
        #[serde(default)]
        if_absent: bool,
    },
    /// Merges `patch` into an existing resource's spec (RFC 7396: `null` removes a key).
    Patch {
        /// Kind of the resource.
        kind: String,
        /// Name within its kind.
        id: String,
        /// An RFC 7396 merge patch of the spec.
        #[schema(value_type = serde_json::Value)]
        patch: Json,
        /// The revision the resource has to have.
        #[serde(default)]
        if_rev: Option<u64>,
    },
    /// Removes a resource.
    Delete {
        /// Kind of the resource.
        kind: String,
        /// Name within its kind.
        id: String,
        /// The revision the resource has to have.
        #[serde(default)]
        if_rev: Option<u64>,
    },
    /// Moves a list entry before or after another of its kind; neither moves it last.
    Move {
        /// Kind of the resource.
        kind: String,
        /// Name within its kind.
        id: String,
        /// The entry to move before.
        #[serde(default)]
        before: Option<String>,
        /// The entry to move after.
        #[serde(default)]
        after: Option<String>,
        /// The revision the resource has to have.
        #[serde(default)]
        if_rev: Option<u64>,
    },
    /// Sets the value at a slash-separated path of the document `GET
    /// /admin/v0/config/effective` shows. `expect`, when sent, must equal what that
    /// document holds there now (an absent value equals `null`, `[]` and `{}`).
    Set {
        /// Slash-separated path of the effective document.
        path: String,
        /// The new value at the path.
        #[schema(value_type = serde_json::Value)]
        value: Json,
        /// What the document has to hold at the path now.
        #[serde(default, deserialize_with = "present")]
        #[schema(value_type = Option<serde_json::Value>)]
        expect: Option<Json>,
    },
    /// Removes the value at a document path.
    Unset {
        /// Slash-separated path of the effective document.
        path: String,
        /// What the document has to hold at the path now.
        #[serde(default, deserialize_with = "present")]
        #[schema(value_type = Option<serde_json::Value>)]
        expect: Option<Json>,
    },
}

impl std::fmt::Debug for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The JSON values may hold keys: leave them out.
        let (name, kind, id) = match self {
            Self::Check { kind, id, revisions } => {
                return f
                    .debug_struct("Check")
                    .field("kind", kind)
                    .field("id", id)
                    .field("revisions", revisions)
                    .finish();
            }
            Self::Move {
                kind,
                id,
                before,
                after,
                if_rev,
            } => {
                return f
                    .debug_struct("Move")
                    .field("kind", kind)
                    .field("id", id)
                    .field("before", before)
                    .field("after", after)
                    .field("if_rev", if_rev)
                    .finish();
            }
            Self::Put { kind, id, .. } => ("Put", Some(kind), id),
            Self::Patch { kind, id, .. } => ("Patch", Some(kind), id),
            Self::Delete { kind, id, .. } => ("Delete", Some(kind), id),
            Self::Set { path, .. } => ("Set", None, path),
            Self::Unset { path, .. } => ("Unset", None, path),
        };
        let mut out = f.debug_struct(name);
        match kind {
            Some(kind) => out.field("kind", kind).field("id", id),
            None => out.field("path", id),
        };
        out.finish_non_exhaustive()
    }
}

/// Tells an explicit `null` from an absent field.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Json>, D::Error> {
    Json::deserialize(d).map(Some)
}

/// One resource a revision changed, with secrets hidden. `None` before is a creation,
/// `None` after a deletion.
#[derive(Clone, Serialize)]
pub struct Change {
    pub kind: Kind,
    pub id: String,
    pub before: Option<Json>,
    pub after: Option<Json>,
}

impl std::fmt::Debug for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = |v: &Option<Json>| v.as_ref().map(|_| ck_provider::redact::MASK);
        f.debug_struct("Change")
            .field("kind", &self.kind)
            .field("id", &self.id)
            .field("before", &mask(&self.before))
            .field("after", &mask(&self.after))
            .finish()
    }
}

/// A successful commit or dry run.
pub struct Committed {
    /// The new revision, or the current one when nothing changed or on a dry run.
    pub rev: u64,
    /// Whether a revision was written.
    pub written: bool,
    pub changes: Vec<Change>,
    pub config: Config,
    pub digest: String,
    /// The config file text the resources compiled to (secrets included).
    pub text: String,
    pub resources: Vec<Resource>,
}

impl std::fmt::Debug for Committed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Committed")
            .field("rev", &self.rev)
            .field("written", &self.written)
            .field("changes", &self.changes.len())
            .finish_non_exhaustive()
    }
}

/// The config the store holds now.
pub struct Loaded {
    pub rev: u64,
    pub config: Config,
    pub digest: String,
    /// The config file text the resources compiled to (secrets included).
    pub text: String,
    pub resources: Vec<Resource>,
}

#[derive(Debug)]
pub struct CommitError {
    pub status: u16,
    pub code: &'static str,
    /// Boxed: the error travels in every store `Result`, which stays small.
    pub fault: Box<Fault>,
}

impl CommitError {
    fn new(status: u16, code: &'static str, resource: Option<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            fault: Box::new(Fault::new(resource, message)),
        }
    }
    /// A 422 for a config that cannot be stored.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(422, "invalid_config", None, message)
    }
    fn at(mut self, path: &str) -> Self {
        self.fault.pointer = Some(format!("/{}", path.trim_matches('/')));
        self
    }
    /// A 400 for new text that holds a secret or a card number. It names the field and
    /// never the text; a resource whose own id is refused shows as its kind.
    fn sensitive(resource: Option<&Resource>, pointer: String) -> Self {
        let resource = resource.map(|r| {
            if ck_config::sensitive::found(&r.id) {
                r.kind.name().to_owned()
            } else {
                r.key()
            }
        });
        let message = format!("{pointer}: holds a secret or a card number; remove it");
        let mut error = Self::new(400, "sensitive_value", resource, message);
        error.fault.pointer = Some(pointer);
        error
    }
    /// A 400 or a 409 for what no write may add. It names the field, never the value.
    pub(crate) fn refused(fault: Fault) -> Self {
        let code = fault.code.unwrap_or(resources::INVALID_VALUE);
        let status = if code == resources::DUPLICATE_KEY { 409 } else { 400 };
        Self {
            status,
            code,
            fault: Box::new(fault),
        }
    }
    fn db(e: impl std::fmt::Display) -> Self {
        Self::new(500, "store_failed", None, e.to_string())
    }
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.fault)
    }
}

impl std::error::Error for CommitError {}

impl ConfigStore {
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn conn(&self) -> anyhow::Result<StoreConnection<'_>> {
        self.connect(false)
    }

    fn connect(&self, writing: bool) -> anyhow::Result<StoreConnection<'_>> {
        match &self.conn {
            Some(conn) => Ok(StoreConnection::Memory(
                conn.lock().unwrap_or_else(PoisonError::into_inner),
            )),
            None => self
                .disk
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing working database"))?
                .connection(writing),
        }
    }

    /// Whether nothing was ever stored: a first start imports `config.yaml` then.
    pub fn is_empty(&self) -> bool {
        self.current().revisions.is_empty()
    }

    /// A coherent immutable accepted version, independent of storage availability.
    pub fn snapshot(&self) -> (u64, Vec<Resource>) {
        let state = self.current();
        (state.rev(), state.resources.as_ref().clone())
    }

    /// The config the stored resources compile to.
    pub fn load(&self) -> Result<Loaded, Fault> {
        let (rev, resources) = self.snapshot();
        let (config, text) = resources::config(&resources).map_err(|f| culprit(&resources, &resources, f))?;
        Ok(Loaded {
            rev,
            config,
            digest: public_digest(&resources),
            text,
            resources,
        })
    }
}

fn fault_422(f: Fault) -> CommitError {
    CommitError {
        status: 422,
        code: f.code.unwrap_or("invalid_config"),
        fault: Box::new(f),
    }
}

/// Attribute a document-wide fault only if a changed resource fails for the same reason.
fn culprit(current: &[Resource], next: &[Resource], mut fault: Fault) -> Fault {
    if fault.resource.is_some() {
        return fault;
    }
    let changed = next
        .iter()
        .filter(|r| !current.iter().any(|c| c == *r) || current.len() == next.len() && current == next);
    for r in changed {
        if resources::config(std::slice::from_ref(r))
            .is_err_and(|alone| alone.message == fault.message && alone.code == fault.code)
        {
            fault.resource = Some(r.key());
            break;
        }
    }
    fault
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn public_digest(resources: &[Resource]) -> String {
    let mut shown: Vec<_> = resources.iter().map(resources::redacted).collect();
    shown.sort_by(|a, b| (a.kind, a.ord, &a.id).cmp(&(b.kind, b.ord, &b.id)));
    for r in &mut shown {
        r.rev = 0;
        r.created_rev = 0;
    }
    let mut public = serde_json::to_value(&shown).expect("JSON resources");
    public.sort_all_objects();
    digest(&public.to_string())
}

#[cfg(test)]
mod tests;
