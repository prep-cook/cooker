// The store keeps the credential set, revisions and epoch, persistence, provenance, refresh
// documents, registrations, 401 rejections, activity and cooldown persistence; selection,
// probes, suspensions and outcome recording are ck-data-control's `Selector` over ck-quota's
// `Upstream`, which this store reaches through [`DataControl::selector`].
//! The runtime credential store.

mod admission;
mod cooldowns;
mod file_commits;
mod outcomes;
mod patch;
mod reconcile;
pub(crate) mod refresh;
mod refresh_view;
mod registration;
mod suspension;
mod writes;
use admission::{codex_patched, publish_metadata_proxy};
pub(crate) use refresh::CodexRefreshes;
use registration::{register_change, unchanged};

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use ck_config::Config;
use ck_data_control::DataControl;
use ck_provider::candidate::Rules;
use ck_provider::credential::{Credential, Source};
use tokio_util::sync::CancellationToken;

use crate::store::cooldowns::{Backend, Writer};

#[cfg(test)]
#[path = "credential_store_tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::stall_next_write;
#[derive(Debug, PartialEq, Eq)]
pub enum PatchError {
    NotFound,
    /// The credential changed since the caller read it; re-read and retry.
    Stale {
        current: u64,
    },
    /// The stored document is not the one that the write names.
    Changed,
    /// `type` decides the executor and cannot change in place.
    TypeIsImmutable,
    /// Config-sourced credentials persist through the config document, not here.
    ConfigBacked,
    Io(String),
    /// Another holder has the credential lock of this Codex file. The writer releases
    /// what it holds, waits for the lock ([`Runtime::lock_codex_file`]) and retries.
    LockBusy(std::path::PathBuf),
}

/// What a token refresh commits under ([`CredentialStore::apply_refresh`]).
#[derive(Debug, Clone)]
pub(crate) struct RefreshFence {
    /// The registration and credential version the refresh started under
    /// ([`CredentialStore::get_registered`]).
    pub registered: Registered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttemptStats {
    pub success: u64,
    pub failure: u64,
    pub cancelled: u64,
}

struct Inner {
    creds: Arc<Vec<Arc<Credential>>>,
    /// Last revision handed out. Revisions are never reused.
    generation: u64,
    /// Bumped on every reconcile and patch, including pure removals.
    epoch: u64,
}

/// Pending background refreshes after a 401, and the last token rotations.
#[derive(Debug, Clone, Default)]
pub(crate) struct Rejections {
    /// The rejected revision of each credential and when the 401 was recorded.
    pub pending: HashMap<String, (u64, Instant)>,
    /// The revision each credential's last token rotation committed, and when.
    pub refreshed: HashMap<String, (u64, Instant)>,
}

pub struct CredentialStore {
    pub(crate) quota_reports: crate::reported_quota::Reports,
    inner: RwLock<Inner>,
    /// The provider rules of the installed configuration (the per-account cooling switch of
    /// the old `Policy`); the runtime replaces them on every publication.
    pub(crate) rules: RwLock<Arc<Rules>>,
    /// Selection and upstream state (old `scheduler`): the store resets, reconciles and
    /// persists through it, and never selects.
    control: Arc<DataControl>,
    stats: [AtomicU64; 3],
    prepare_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Go 8a01bc02: a credential file is written with `inner` unlocked. Each
    /// credential's lock serializes its own writes, and the reload gate (shared by
    /// writes, exclusive for a set replacement) keeps a reload from landing between a
    /// write and its publication.
    write_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    reload: RwLock<()>,
    /// Whether `save-cooldown-status` is on.
    save_cooldowns: AtomicBool,
    /// Cooldowns persist through SQLite or an explicit test backend.
    cooldown_backend: RwLock<Option<Arc<dyn Backend>>>,
    /// The SQLite authority for file credentials.
    backend: Arc<crate::store::credential_store::CredentialDb>,
    /// Serializes snapshot submission; SQLite writes happen on one coalescing worker.
    cooldown_write: Mutex<Option<Writer>>,
    activity: Mutex<HashMap<String, CredentialActivity>>,
    verification: Mutex<HashMap<String, String>>,
    /// Credential revisions whose file already holds Go's persisted form.
    persisted: Mutex<HashMap<String, u64>>,
    /// At most one normalization job and one latest revision per credential.
    persisting: Mutex<HashMap<String, Arc<Credential>>>,
    persistence_tasks: tokio_util::task::TaskTracker,
    /// What each file credential's metadata was built from, by ID ([`Provenance`]).
    provenance: Mutex<HashMap<String, Provenance>>,
    /// Marked on every epoch bump, so background loops sleep until the set changes.
    changed: tokio::sync::watch::Sender<()>,
    /// Codex credentials an upstream answered 401, and the last token rotations, for the
    /// background refresh (Go `RejectedAccessToken`, `scheduleUnauthorizedRefresh` and
    /// `LastRefreshedAt`).
    unauthorized: Mutex<Rejections>,
    unauthorized_noted: tokio::sync::watch::Sender<()>,
    /// Ends the upstream WebSocket sessions a removed credential serves (set by the
    /// runtime to [`ck_provider::executors::Executors::credential_session_closer`]).
    pub(crate) session_closer: std::sync::OnceLock<SessionCloser>,
    live_sockets: Mutex<HashMap<String, CancellationToken>>,
    /// Takes Go's error event of each failed attempt (set by the runtime).
    pub(crate) error_events: std::sync::OnceLock<Arc<crate::observability::usage::UsageQueue>>,
    /// What a refresh of each credential starts under, registered with every change to
    /// the set ([`Self::register`]).
    registrations: Mutex<HashMap<String, Registered>>,
    /// Logins the upstream suspended, by credential ID with their [`Registered::since`],
    /// until the store holds them as disabled.
    suspending: Mutex<HashMap<String, u64>>,
}

/// Ends the upstream WebSocket sessions of one removed credential.
type SessionCloser = Box<dyn Fn(&str) + Send + Sync>;

/// What a refresh of a credential started under: Go `RegistrationEpoch`, set when the
/// credential's ID enters the set and kept while it is registered again, and
/// `CredentialVersion`, bumped by every registration that changes its tokens or keys. A
/// refresh that meets another registration or version drops its result, as Go's does,
/// unless a Codex token partition it refreshed still applies.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Registered {
    pub registration: u64,
    pub credential_version: u64,
    /// The first revision of the present login: its registration, new tokens other than a
    /// refresh's, or its last change from disabled to enabled. A suspension found by an
    /// attempt of an older revision is not this login's.
    pub since: u64,
}

/// Why a background refresh was queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshTrigger {
    /// The credential crossed the executor's ordinary preparation deadline.
    Due,
    /// A quota read needs an ordinary refresh but cannot block the account on failure.
    Quota,
    /// An upstream 401 rejected this exact credential revision while it was not due.
    Unauthorized,
}

/// The frozen identity a background reservation may refresh. A replacement under the
/// same ID has another revision, registration or credential version and is not this
/// job's credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QueuedRefresh {
    pub revision: u64,
    pub registered: Registered,
    pub trigger: RefreshTrigger,
}

impl QueuedRefresh {
    pub(super) fn same_credential(self, other: Self) -> bool {
        self.revision == other.revision && self.registered == other.registered
    }
}

/// The document that a file credential's metadata was built from at one revision.
#[derive(Clone)]
pub struct Provenance {
    pub revision: u64,
    /// SHA-256 of the file bytes the revision was loaded from or committed as.
    pub sha256: [u8; 32],
}

/// How [`CredentialStore::commit_file_backed`] commits a management save.
pub struct Commit {
    /// The normalized bytes used to synthesize `next`; persisted when `write` is true.
    pub bytes: Vec<u8>,
    /// `false` when the canonical source already holds an equal document: retain its
    /// original bytes while durably acknowledging the save before publishing `next`.
    pub write: bool,
    /// What SQLite must still hold under the write lock, else `Stale`: `Some(None)`
    /// for no document, `Some(Some(hash))` for those bytes; `None` skips the check.
    pub disk: Option<Option<[u8; 32]>>,
}

/// A credential as a write published it, and the SHA-256 of the document that the write stored.
pub type Saved = (Arc<Credential>, [u8; 32]);

pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

impl CredentialStore {
    pub fn new(
        credentials: Vec<Credential>,
        backend: Arc<crate::store::credential_store::CredentialDb>,
        control: Arc<DataControl>,
        rules: Rules,
    ) -> Arc<Self> {
        let mut inner = Inner {
            creds: Arc::default(),
            generation: 0,
            epoch: 0,
        };
        for mut cred in credentials {
            inner.generation += 1;
            cred.revision = inner.generation;
            Arc::make_mut(&mut inner.creds).push(Arc::new(cred));
        }
        let mut registrations = HashMap::new();
        register_change(&mut registrations, &[], &inner.creds, |_| {});
        Arc::new(Self {
            inner: RwLock::new(inner),
            rules: RwLock::new(Arc::new(rules)),
            control,
            stats: Default::default(),
            prepare_locks: Mutex::default(),
            write_locks: Mutex::default(),
            reload: RwLock::default(),
            save_cooldowns: AtomicBool::default(),
            cooldown_backend: RwLock::default(),
            backend,
            cooldown_write: Mutex::default(),
            activity: Mutex::default(),
            verification: Mutex::default(),
            persisted: Mutex::default(),
            persisting: Mutex::default(),
            persistence_tasks: tokio_util::task::TaskTracker::new(),
            provenance: Mutex::default(),
            changed: tokio::sync::watch::Sender::new(()),
            unauthorized: Mutex::default(),
            unauthorized_noted: tokio::sync::watch::Sender::new(()),
            session_closer: std::sync::OnceLock::new(),
            live_sockets: Mutex::default(),
            error_events: std::sync::OnceLock::new(),
            registrations: Mutex::new(registrations),
            quota_reports: Default::default(),
            suspending: Mutex::default(),
        })
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall(&self) -> std::time::SystemTime {
        std::time::SystemTime::now()
    }

    pub fn credential_backend(&self) -> Arc<crate::store::credential_store::CredentialDb> {
        self.backend.clone()
    }

    /// The store's part of shutdown: queued credential normalization finishes, the recovery
    /// admission is checked before and after the cooldown writer's final checkpoint, and a
    /// lost checkpoint makes the shutdown incomplete.
    pub(crate) async fn finish_shutdown(self: &Arc<Self>) -> anyhow::Result<()> {
        self.persistence_tasks.close();
        self.persistence_tasks.wait().await;
        let store = self.clone();
        let settled = self
            .persistence_tasks
            .spawn_blocking(move || {
                let admission = store.credential_backend().admit_work();
                // Stop and join the coalescing thread outside its registry lock.
                let cooldown = store
                    .cooldown_write
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let cooldown = cooldown.map_or(Ok(()), Writer::stop);
                admission?;
                store.credential_backend().admit_work()?;
                cooldown.map_err(|error| anyhow::anyhow!("final cooldown checkpoint failed: {error}"))?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
        // A recovered required projection can queue normalization during settlement.
        self.persistence_tasks.wait().await;
        match settled {
            Ok(Ok(())) => Ok(()),
            // An unresolved publication keeps its recovery workspace; a lost cooldown
            // checkpoint alone has nothing left to recover.
            Ok(Err(error)) => Err(error.context("configuration shutdown incomplete")),
            Err(_) => anyhow::bail!("configuration shutdown incomplete"),
        }
    }

    pub fn snapshot(&self) -> Vec<Arc<Credential>> {
        self.read().creds.as_ref().clone()
    }

    /// Capture auth-list rows and the original document digests of those exact revisions.
    /// A row whose provenance has not been published yet has no delete precondition.
    pub(crate) fn snapshot_with_source_digests(&self) -> (Vec<Arc<Credential>>, HashMap<u64, [u8; 32]>) {
        let inner = self.read();
        let provenance = self.provenance.lock().unwrap_or_else(PoisonError::into_inner);
        let digests = inner
            .creds
            .iter()
            .filter_map(|c| {
                let source = provenance.get(&c.id).filter(|source| source.revision == c.revision)?;
                Some((c.revision, source.sha256))
            })
            .collect();
        (inner.creds.as_ref().clone(), digests)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Credential>> {
        self.read().creds.iter().find(|c| c.id == id).cloned()
    }

    /// The credential set with the epoch it belongs to, read together: a later
    /// [`Self::epoch`] equal to it means the set is unchanged (every add, edit, token change
    /// and removal bumps the epoch).
    pub fn epoch_snapshot(&self) -> (u64, Vec<Arc<Credential>>) {
        self.with_epoch(|epoch, creds| (epoch, creds.as_ref().clone()))
    }
    /// Capture config and rules with this epoch, before a combined reconciliation can publish.
    pub(crate) fn with_epoch<T>(&self, capture: impl FnOnce(u64, &Arc<Vec<Arc<Credential>>>) -> T) -> T {
        let inner = self.read();
        capture(inner.epoch, &inner.creds)
    }
    pub(crate) fn install_config(&self, config: Arc<Config>, rules: Arc<Rules>) {
        let mut current = self.rules.write().unwrap_or_else(PoisonError::into_inner);
        self.control.configure(config);
        *current = rules;
    }

    /// Resolves after the next change to the credential set or any credential.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// Changes whenever the credential set or any credential changes.
    pub fn epoch(&self) -> u64 {
        self.read().epoch
    }

    /// Serializes preparation of one credential across concurrent requests.
    pub fn prepare_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.prepare_locks.lock().unwrap_or_else(PoisonError::into_inner);
        locks.entry(id.to_owned()).or_default().clone()
    }

    /// Register before the dial, under the same lock as removal. A stale selection must
    /// not open a socket after its sign-in has already left the set.
    pub(crate) fn live_socket(&self, credential: &Credential) -> Option<CancellationToken> {
        let mut sockets = self.live_sockets.lock().unwrap_or_else(PoisonError::into_inner);
        self.can_dispatch(credential)
            .then(|| sockets.entry(credential.id.clone()).or_default().clone())
    }

    /// Go `Service.removeAuth` (1e37b52b): a credential that left the set ends only the
    /// upstream WebSocket sessions it serves. Runs with the set's locks released.
    fn close_sessions(&self, removed: Vec<String>) {
        for id in removed {
            let token = self
                .live_sockets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            if let Some(token) = token {
                token.cancel();
            }
            if let Some(close) = self.session_closer.get() {
                close(&id);
            }
        }
    }

    pub(crate) fn observed_epoch(&self, epoch: u64) -> bool {
        self.read().epoch == epoch
    }

    pub(crate) fn observed_slot(&self, epoch: u64, selected: &Arc<Credential>) -> Option<u32> {
        let inner = self.read();
        if epoch != inner.epoch {
            return None;
        }
        u32::try_from(inner.creds.iter().position(|c| Arc::ptr_eq(c, selected))? + 1).ok()
    }
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Old `scheduler.reconcile(&creds)`: the selection bindings and upstream state keep
    /// only the credentials still in the set.
    fn reconcile_selection(&self, creds: &[Arc<Credential>]) {
        let ids: Vec<&str> = creds.iter().map(|c| c.id.as_str()).collect();
        self.control.selector().reconcile(&ids);
        self.verification
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|id, _| ids.contains(&id.as_str()));
    }

    /// The provider rules of the installed configuration.
    pub fn rules(&self) -> Arc<Rules> {
        self.rules.read().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// Per-credential outcome counters for management views (Go `Auth.Success`/`Failed`
/// and its 20 x 10-minute recent-request ring). Additive read API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CredentialActivity {
    pub success: u64,
    pub failed: u64,
    /// `(bucket, success, failed)` for the most recent buckets, where `bucket` is
    /// Unix seconds / 600; at most 20 entries, oldest first.
    pub recent: Vec<(i64, u64, u64)>,
}

pub const RECENT_BUCKET_SECONDS: i64 = 600;
const RECENT_BUCKETS: usize = 20;

/// A replacement returned to the caller is not necessarily the result of its refresh.
pub(crate) enum RefreshAdmission {
    /// Published as the credential, with the hash of the document stored for it: `None` when
    /// there was nothing to store.
    Committed(Arc<Credential>, Option<[u8; 32]>),
    /// Dropped, nothing changed: the credential as it is.
    Discarded(Arc<Credential>),
}

impl RefreshAdmission {
    pub(crate) fn credential(self) -> Arc<Credential> {
        match self {
            Self::Committed(c, _) | Self::Discarded(c) => c,
        }
    }

    /// The credential, with the hash of the document that this refresh stored, if it did.
    pub(crate) fn saved(self) -> (Arc<Credential>, Option<[u8; 32]>) {
        match self {
            Self::Committed(c, stored) => (c, stored),
            Self::Discarded(c) => (c, None),
        }
    }
}
