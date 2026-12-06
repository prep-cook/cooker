// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs (:1694-3694, the
// credential store, and :4136-4204, `credentials_changed`). Per the L2f parent ruling D1 the
// store keeps the credential set, revisions and epoch, persistence, provenance, refresh
// documents, registrations, 401 rejections, activity and cooldown persistence; selection,
// probes, suspensions and outcome recording are ck-data-control's `Selector` over ck-quota's
// `Upstream`, which this store reaches through [`DataControl::selector`]. Body changes are
// listed in verification.md '## 通道 L2f'.
//! The runtime credential store.

pub(crate) mod refresh;
mod refresh_view;
pub(crate) use refresh::CodexRefreshes;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use ck_config::Config;
use ck_data_control::DataControl;
use ck_data_control::select::{Failure, Outcome};
use ck_provider::candidate::{Rules, token_fingerprint};
use ck_provider::credential::{Credential, MetadataPatch, Source};
use ck_provider::exec::ExecError;
use ck_provider::gostr::GoStr;
use ck_provider::json::GoValue;
use ck_utils::cooldown;
use serde_json::{Map, Value};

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
    inner: RwLock<Inner>,
    /// The provider rules of the installed configuration (the per-account cooling switch of
    /// the old `Policy`); the runtime replaces them on every publication.
    pub(crate) rules: RwLock<Arc<Rules>>,
    /// Selection and upstream state (old `scheduler`): the store resets, reconciles and
    /// persists through it, and never selects.
    control: Arc<DataControl>,
    #[cfg(test)]
    pub(crate) clock: std::sync::OnceLock<Arc<crate::testing::SchedulerClock>>,
    stats: [AtomicU64; 3],
    prepare_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Go 8a01bc02: a credential file is written with `inner` unlocked. Each
    /// credential's lock serializes its own writes, and the reload gate (shared by
    /// writes, exclusive for a set replacement) keeps a reload from landing between a
    /// write and its publication.
    write_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    reload: RwLock<()>,
    /// `auth-dir` while `save-cooldown-status` is on (Go `cooldownStore`).
    cooldown_dir: RwLock<Option<std::path::PathBuf>>,
    /// Cooldowns persist through SQLite or an explicit test backend.
    cooldown_backend: RwLock<Option<Arc<dyn cooldown::Backend>>>,
    /// The SQLite authority for file credentials.
    backend: Arc<crate::store::credential_store::CredentialDb>,
    /// Serializes snapshot submission; SQLite writes happen on one coalescing worker.
    cooldown_write: Mutex<Option<cooldown::Writer>>,
    activity: Mutex<HashMap<String, CredentialActivity>>,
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
    /// What a refresh of each credential starts under, registered with every change to
    /// the set ([`Self::register`]).
    registrations: Mutex<HashMap<String, Registered>>,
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
}

/// Why a background refresh was queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshTrigger {
    /// The credential crossed the executor's ordinary preparation deadline.
    Due,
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

/// The source of [`Registered::registration`] numbers.
static REGISTRATIONS: AtomicU64 = AtomicU64::new(1);

/// [`CredentialStore::register`] on the map itself.
fn register_change(
    registrations: &mut HashMap<String, Registered>,
    before: &[Arc<Credential>],
    after: &[Arc<Credential>],
) {
    let previous: HashMap<&str, &Credential> = before.iter().map(|c| (c.id.as_str(), &**c)).collect();
    let mut registered = Vec::new();
    for c in after {
        let previous = previous.get(c.id.as_str());
        if previous.is_some_and(|p| p.revision == c.revision) {
            continue;
        }
        let kept = previous.and_then(|_| registrations.get(&c.id).copied());
        let next = match (kept, previous) {
            (Some(kept), Some(previous)) => Registered {
                registration: kept.registration,
                credential_version: kept.credential_version + u64::from(credentials_changed(previous, c)),
            },
            _ => Registered {
                registration: REGISTRATIONS.fetch_add(1, Ordering::Relaxed),
                credential_version: 1,
            },
        };
        registered.push((c.id.clone(), next));
    }
    let live: std::collections::HashSet<&str> = after.iter().map(|c| c.id.as_str()).collect();
    for id in previous.keys().filter(|id| !live.contains(*id)) {
        registrations.remove(*id);
    }
    registrations.extend(registered);
}

/// The ids in `before` that `after` no longer has.
fn removed_ids(before: &[Arc<Credential>], after: &[Arc<Credential>]) -> Vec<String> {
    let kept: std::collections::HashSet<&str> = after.iter().map(|c| c.id.as_str()).collect();
    before
        .iter()
        .filter(|c| !kept.contains(c.id.as_str()))
        .map(|c| c.id.clone())
        .collect()
}

/// Whether `key` is set to `true` on `credential` (Go `isRuntimeOnlyAuth`).
fn marked(credential: &Credential, key: &str) -> bool {
    credential
        .attributes
        .get(key)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// What a file credential's metadata was built from at one revision. Go holds a loaded
/// file's numbers as float64 read from its text, and a saved record's numbers as that
/// save held them; a management save reproduces them only from this, never from the
/// file as it is now, which may have changed since without a reload.
#[derive(Clone)]
pub struct Provenance {
    pub revision: u64,
    /// SHA-256 of the file bytes the revision was loaded from or committed as.
    pub sha256: [u8; 32],
    /// The document a management save committed (Go's metadata after that save); `None`
    /// for a load, where Go's metadata is the float64 reading of those bytes.
    pub doc: Option<Arc<GoValue>>,
    /// `doc` is the text of the bytes the record was loaded from (numbers as written,
    /// read as float64 by a save) with a refresh's values in place, not Go's metadata.
    pub loaded: bool,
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
    /// Go's metadata after the save, recorded as the new revision's [`Provenance`].
    pub doc: Option<Arc<GoValue>>,
}

/// A value a refresh set, as Go holds it (integers exact, other numbers float64), or
/// with `literal` its number text as written.
fn go_typed(v: &Value, literal: bool) -> GoValue {
    match v {
        Value::Null => GoValue::Null,
        Value::Bool(b) => GoValue::Bool(*b),
        Value::Number(n) if literal || n.is_i64() || n.is_u64() => GoValue::Number(n.to_string()),
        Value::Number(n) => {
            let text = n.to_string();
            GoValue::Number(
                ck_provider::json::json_float(ck_provider::json::parse_float(text.as_bytes())).unwrap_or(text),
            )
        }
        Value::String(s) => GoValue::String(s.clone()),
        Value::Array(items) => GoValue::Array(items.iter().map(|v| go_typed(v, literal)).collect()),
        Value::Object(map) => GoValue::Object(map.iter().map(|(k, v)| (k.clone(), go_typed(v, literal))).collect()),
    }
}

pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

/// A ck-quota upstream record as the ck-utils cooldown store saves it (both are the
/// baseline `cooldown_store::Record`, field for field).
fn stored(record: ck_quota::upstream::Record) -> cooldown::Record {
    let ck_quota::upstream::Record {
        provider,
        auth_id,
        model,
        status,
        next_retry_after,
        reason,
        quota,
        last_error,
        updated_at,
    } = record;
    cooldown::Record {
        provider,
        auth_id,
        model,
        status,
        next_retry_after,
        reason,
        quota: cooldown::Quota {
            exceeded: quota.exceeded,
            reason: quota.reason,
            next_recover_at: quota.next_recover_at,
            backoff_level: quota.backoff_level,
            observed_at: quota.observed_at,
            trust_windows: quota.trust_windows,
        },
        last_error: last_error.map(|e| cooldown::LastError {
            code: e.code,
            message: e.message,
            retryable: e.retryable,
            http_status: e.http_status,
        }),
        updated_at,
    }
}

/// A saved cooldown record as ck-quota restores it.
fn restored(record: &cooldown::Record) -> ck_quota::upstream::Record {
    use ck_quota::upstream as records;
    records::Record {
        provider: record.provider.clone(),
        auth_id: record.auth_id.clone(),
        model: record.model.clone(),
        status: record.status.clone(),
        next_retry_after: record.next_retry_after,
        reason: record.reason.clone(),
        quota: records::Quota {
            exceeded: record.quota.exceeded,
            reason: record.quota.reason.clone(),
            next_recover_at: record.quota.next_recover_at,
            backoff_level: record.quota.backoff_level,
            observed_at: record.quota.observed_at,
            trust_windows: record.quota.trust_windows,
        },
        last_error: record.last_error.as_ref().map(|e| records::LastError {
            code: e.code.clone(),
            message: e.message.clone(),
            retryable: e.retryable,
            http_status: e.http_status,
        }),
        updated_at: record.updated_at,
    }
}

/// Go `isUnauthorizedError` on a classified failure (old `classify::names_unauthorized`,
/// which reads the same status and `err.Error()` text the failure carries).
fn names_unauthorized(failure: &Failure) -> bool {
    let raw = failure.text.go_lower();
    failure.go_status == 401 || raw.contains("status 401") || raw.contains("401 unauthorized")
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
        register_change(&mut registrations, &[], &inner.creds);
        Arc::new(Self {
            inner: RwLock::new(inner),
            rules: RwLock::new(Arc::new(rules)),
            control,
            #[cfg(test)]
            clock: Default::default(),
            stats: Default::default(),
            prepare_locks: Mutex::default(),
            write_locks: Mutex::default(),
            reload: RwLock::default(),
            cooldown_dir: RwLock::default(),
            cooldown_backend: RwLock::default(),
            backend,
            cooldown_write: Mutex::default(),
            activity: Mutex::default(),
            persisted: Mutex::default(),
            persisting: Mutex::default(),
            persistence_tasks: tokio_util::task::TaskTracker::new(),
            provenance: Mutex::default(),
            changed: tokio::sync::watch::Sender::new(()),
            unauthorized: Mutex::default(),
            unauthorized_noted: tokio::sync::watch::Sender::new(()),
            session_closer: std::sync::OnceLock::new(),
            registrations: Mutex::new(registrations),
        })
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = self.clock.get() {
            return clock.now();
        }
        Instant::now()
    }

    fn wall(&self) -> std::time::SystemTime {
        #[cfg(test)]
        if let Some(clock) = self.clock.get() {
            return clock.wall();
        }
        std::time::SystemTime::now()
    }

    pub fn credential_backend(&self) -> Arc<crate::store::credential_store::CredentialDb> {
        self.backend.clone()
    }

    /// A successful save precedes publication, including when the working file already
    /// holds these bytes. SQLite commits synchronously with its materialized view.
    fn credential_command(&self) -> Result<crate::store::credential_store::CredentialCommand<'_>, PatchError> {
        self.backend.command().map_err(|e| PatchError::Io(e.to_string()))
    }

    fn granted_command(&self) -> Result<crate::store::credential_store::CredentialCommand<'_>, PatchError> {
        self.backend
            .granted_command()
            .map_err(|e| PatchError::Io(e.to_string()))
    }

    pub(crate) fn grant_blocks(&self, credential: &Credential) -> bool {
        let Source::File(path) = &credential.source else {
            return false;
        };
        self.backend.required_source(path).is_some_and(|required| {
            self.provenance(&credential.id)
                .is_none_or(|source| source.revision != credential.revision || Some(source.sha256) != required)
        })
    }

    fn save_document(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        path: &Path,
        bytes: &[u8],
    ) -> Result<(), PatchError> {
        #[cfg(test)]
        tests::stall_write(path);
        command
            .as_mut()
            .ok_or(PatchError::ConfigBacked)?
            .save(path, bytes)
            .map_err(|e| PatchError::Io(e.to_string()))
    }

    /// Credential `id` and what a refresh of it starts under: its registration and
    /// credential version ([`Registered`]), read together.
    pub(crate) fn get_registered(&self, id: &str) -> Option<(Arc<Credential>, Registered)> {
        let inner = self.read();
        let credential = inner.creds.iter().find(|c| c.id == id)?.clone();
        Some((credential, self.registered(id)))
    }

    /// What a refresh of `id` starts under; zeros for none.
    fn registered(&self, id: &str) -> Registered {
        self.registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    /// Checks a refresh outcome of credential `id` (Go reads `m.auths[id]` under
    /// `m.mu`): the current credential while it is under `registration` (`NotFound`
    /// otherwise) and, given `at`, still at that revision and credential version
    /// (`Stale` otherwise).
    pub(crate) fn record_refresh(
        &self,
        id: &str,
        registration: u64,
        at: Option<(u64, u64)>,
    ) -> Result<Arc<Credential>, PatchError> {
        let inner = self.read();
        let current = inner.creds.iter().find(|c| c.id == id).ok_or(PatchError::NotFound)?;
        let registered = self.registered(id);
        if registered.registration != registration {
            return Err(PatchError::NotFound);
        }
        if at.is_some_and(|at| at != (current.revision, registered.credential_version)) {
            return Err(PatchError::Stale {
                current: current.revision,
            });
        }
        Ok(current.clone())
    }

    /// Registers a change to the set from `before` to `after` (the credentials it
    /// replaced, and the set or the credentials replacing them); called with the change,
    /// under the write lock. Go `Register` gives an auth new to the manager the next
    /// epoch for its ID; `Update` keeps it, and bumps its credential version when its
    /// credentials changed (`updateInternal`, `CredentialsChanged`). A credential that
    /// leaves the set loses its registration (Go `Manager.Remove`).
    fn register(&self, before: &[Arc<Credential>], after: &[Arc<Credential>]) {
        let mut registrations = self.registrations.lock().unwrap_or_else(PoisonError::into_inner);
        register_change(&mut registrations, before, after);
    }

    /// Go `ApplyConfigWithCooldownStateStore` plus the restore that follows a config
    /// update: the current state goes to the old store before the swap, and a newly
    /// enabled store is restored from. `None` disables persistence.
    pub fn configure_cooldown_store(&self, dir: Option<std::path::PathBuf>) {
        if dir.as_ref()
            == self
                .cooldown_dir
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            return;
        }
        if self
            .cooldown_dir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            self.persist_cooldowns();
        }
        *self.cooldown_dir.write().unwrap_or_else(PoisonError::into_inner) = dir.clone();
        if let Some(dir) = dir {
            self.restore_cooldowns(&dir);
        }
    }

    /// Restores cooldowns from the backend when persistence is enabled.
    pub fn set_cooldown_backend(&self, backend: Arc<dyn cooldown::Backend>) {
        *self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(cooldown::Writer::new(backend.clone()));
        *self.cooldown_backend.write().unwrap_or_else(PoisonError::into_inner) = Some(backend);
        let dir = self.cooldown_dir.read().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(dir) = dir {
            self.restore_cooldowns(&dir);
        }
    }

    fn cooldown_backend(&self) -> Option<Arc<dyn cooldown::Backend>> {
        self.cooldown_backend
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Go `RestoreCooldownStates`: live records of live credentials whose cooling is
    /// enabled, then a rewrite that drops everything else.
    fn restore_cooldowns(&self, _dir: &std::path::Path) {
        let Some(records) = self.load_cooldowns() else { return };
        let rules = self.rules();
        self.restore_cooldown_records(&records, &self.read().creds, &rules);
        self.persist_cooldowns();
    }

    fn load_cooldowns(&self) -> Option<Vec<cooldown::Record>> {
        let backend = self.cooldown_backend()?;
        match backend.load() {
            Ok(records) => Some(records),
            Err(error) => {
                tracing::warn!(%error, "failed to restore cooldown state");
                None
            }
        }
    }

    fn restore_cooldown_records(&self, records: &[cooldown::Record], creds: &[Arc<Credential>], rules: &Rules) {
        if records.is_empty() {
            return;
        }
        let upstream = self.control.selector().upstream();
        let (now, wall) = (self.now(), self.wall());
        for record in records {
            let Some(c) = creds.iter().find(|c| c.id == record.auth_id.trim()) else {
                continue;
            };
            if c.disabled || rules.cooling_disabled(c) {
                continue;
            }
            let has_models = records
                .iter()
                .any(|r| r.auth_id.trim() == c.id && !r.model.trim().is_empty());
            upstream.restore(&c.id, &restored(record), has_models, now, wall);
        }
    }

    /// Persists the live cooldowns through the configured backend.
    pub fn persist_cooldowns(&self) {
        self.persist_cooldowns_using(&self.rules());
    }

    fn persist_cooldowns_using(&self, rules: &Rules) {
        if self
            .cooldown_dir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
        {
            return;
        }
        let writer = self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner);
        let wall = self.wall();
        let mut records = {
            let inner = self.read();
            let upstream = self.control.selector().upstream();
            let now = self.now();
            inner
                .creds
                .iter()
                .filter(|c| !c.disabled && !rules.cooling_disabled(c))
                .flat_map(|c| upstream.records(&c.id, &c.provider, now, wall))
                .map(stored)
                .collect::<Vec<_>>()
        };
        records.sort_by(|a, b| (&a.provider, &a.auth_id, &a.model).cmp(&(&b.provider, &b.auth_id, &b.model)));
        if let Some(writer) = &*writer {
            writer.save(records, wall);
        }
    }

    /// The store's part of shutdown (old `Runtime::finish_shutdown`, 546ca49d
    /// runtime/state.rs:676-700): queued credential normalization finishes, the recovery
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
                let cooldown = cooldown.map_or(Ok(()), cooldown::Writer::stop);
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

    #[cfg(test)]
    fn flush_cooldowns(&self) {
        if let Some(writer) = &*self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner) {
            writer.flush();
        }
    }

    fn queue_persist_credential(self: &Arc<Self>, credential: &Arc<Credential>) {
        if !matches!(&credential.source, Source::File(_))
            || credential.disabled
            || marked(credential, "runtime_only")
            || self
                .persisted
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&credential.id)
                == Some(&credential.revision)
        {
            return;
        }
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(_) => {
                if let Err(error) = self.persist_credential(credential) {
                    tracing::warn!(id = %credential.id, ?error, "failed to persist credential");
                }
                return;
            }
        };
        {
            let mut pending = self.persisting.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(latest) = pending.get_mut(&credential.id) {
                if latest.revision < credential.revision {
                    *latest = credential.clone();
                }
                return;
            }
            pending.insert(credential.id.clone(), credential.clone());
        }
        let store = self.clone();
        let mut credential = credential.clone();
        self.persistence_tasks.spawn_blocking_on(
            move || loop {
                if let Err(error) = store.persist_credential(&credential) {
                    tracing::warn!(id = %credential.id, ?error, "failed to persist credential");
                }
                let mut pending = store.persisting.lock().unwrap_or_else(PoisonError::into_inner);
                let latest = pending.get(&credential.id).unwrap();
                if latest.revision == credential.revision {
                    pending.remove(&credential.id);
                    break;
                }
                credential = latest.clone();
            },
            &handle,
        );
    }

    /// Normalizes a live local credential once per revision, after its result.
    fn persist_credential(&self, credential: &Arc<Credential>) -> Result<(), PatchError> {
        let Source::File(path) = &credential.source else {
            return Ok(());
        };
        // Go also skips runtime-only credentials.
        if credential.disabled || marked(credential, "runtime_only") {
            return Ok(());
        }
        {
            let persisted = self.persisted.lock().unwrap_or_else(PoisonError::into_inner);
            if persisted.get(&credential.id) == Some(&credential.revision) {
                return Ok(());
            }
        }
        let backend = self.credential_backend();
        // Result recording must not wait behind an in-flight token grant. Leave the
        // revision unmarked and retry its normalization on a later result.
        let _document_lock = ck_provider::codex_siwc_bind::open_lock_file(path).map_err(PatchError::Io)?;
        if !ck_provider::codex_siwc_bind::try_lock(&_document_lock).map_err(PatchError::Io)? {
            return Ok(());
        }
        backend.restore(path).map_err(|e| PatchError::Io(e.to_string()))?;
        // Written only while the credential is still at this revision: a refresh committed
        // after this request started must not be overwritten with the older token.
        let written = self.write_unlocked(
            &credential.id,
            credential.revision,
            None,
            false,
            |current, _command| {
                let mut metadata = current.metadata.clone();
                metadata.insert("disabled".into(), Value::Bool(current.disabled));
                let go = |bytes: &[u8]| GoValue::parse_f64(bytes);
                // An unreadable file or metadata is skipped (`NotFound`), not reported.
                let Some(target) = serde_json::to_vec(&metadata).ok().and_then(|b| go(&b)) else {
                    return Err(PatchError::NotFound);
                };
                let existing = backend
                    .read(path)
                    .map_err(|e| PatchError::Io(e.to_string()))?
                    .ok_or(PatchError::NotFound)?;
                if self
                    .provenance(&current.id)
                    .is_some_and(|p| p.revision == current.revision && p.sha256 != sha256(&existing))
                {
                    return Err(PatchError::NotFound);
                }
                if go(&existing).as_ref() == Some(&target) {
                    return Ok(Some((Some(path.clone()), existing, ())));
                }
                Ok(Some((Some(path.clone()), target.marshal(), ())))
            },
            |inner, index, bytes, ()| {
                // Same revision: the file now says what memory already meant (absent
                // `disabled` is false, numbers are float64), so memory takes the written
                // form and the watcher's reload finds nothing changed.
                if let Ok(written) = serde_json::from_slice::<Map<String, Value>>(bytes) {
                    let mut next = Credential::clone(&inner.creds[index]);
                    next.metadata = written;
                    Arc::make_mut(&mut inner.creds)[index] = Arc::new(next);
                }
                // The source digest still proves adoption after normalization, even
                // when no exact Go document is available for later metadata edits.
                let id = &inner.creds[index].id;
                if let Some(provenance) = self
                    .provenance
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_mut(id)
                {
                    provenance.sha256 = sha256(bytes);
                }
            },
        );
        match written {
            Ok(_) => {}
            Err(error @ PatchError::Io(_)) => return Err(error),
            Err(_) => return Ok(()),
        }
        self.persisted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(credential.id.clone(), credential.revision);
        Ok(())
    }

    /// Go `updateInternalLocked` for a credential a reload, save or import
    /// replaced with other tokens or another API key (`CredentialsChanged`), enabled
    /// before and after: its unauthorized cooldowns go, so the new token is selectable
    /// at once, and every other cooldown (a model's 429, a live credential quota) stays.
    /// Called with the change, under the write lock; returns whether anything was
    /// cleared, for the caller to persist.
    fn clear_replaced_unauthorized(&self, before: &[Arc<Credential>], after: &[Arc<Credential>]) -> bool {
        let replaced: Vec<&str> = after
            .iter()
            .filter(|next| {
                before
                    .iter()
                    .find(|c| c.id == next.id)
                    .is_some_and(|previous| !previous.disabled && !next.disabled && credentials_changed(previous, next))
            })
            .map(|c| c.id.as_str())
            .collect();
        if replaced.is_empty() {
            return false;
        }
        let upstream = self.control.selector().upstream();
        let now = self.now();
        let mut cleared = false;
        for id in replaced {
            cleared |= upstream.clear_unauthorized(id, now);
        }
        cleared
    }

    /// Go `clearDisabledCooldownStates` after a policy change.
    pub(crate) fn clear_disabled_cooldowns(&self) {
        let rules = self.rules();
        let cleared = {
            let inner = self.read();
            let flags: Vec<(&str, bool)> = inner
                .creds
                .iter()
                .map(|c| (c.id.as_str(), c.disabled || rules.cooling_disabled(c)))
                .collect();
            self.control.selector().upstream().clear_disabled(&flags)
        };
        if cleared {
            self.persist_cooldowns();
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

    /// The dispatch fence: the selected revision still exists and is not disabled or
    /// rejected (including an unreconciled OAuth grant). Mark the dispatch before any
    /// network I/O, without holding the store lock over an await.
    pub(crate) fn can_dispatch(&self, credential: &Credential) -> bool {
        let inner = self.read();
        inner
            .creds
            .iter()
            .any(|c| c.id == credential.id && c.revision == credential.revision && !c.disabled)
            && !self.tokens_rejected(credential)
    }

    /// Records that `refused`, the credential as an upstream refused it with a 401, can no
    /// longer recover, when `error` (its refresh's) is invalid_grant and the store still
    /// holds it with the same tokens and a non-empty access token (Go
    /// `accessTokenRejected`), under the registration the refresh started under
    /// (`registration`, Go `RegistrationEpoch`), so a credential removed and imported
    /// again while the exchange ran is not rejected. Checked and recorded under the
    /// store's read lock, so a replacement or removal lands entirely before or after.
    pub(crate) fn reject_refused(&self, refused: &Credential, registration: u64, error: &ExecError) -> bool {
        if !ck_provider::classify::is_invalid_grant(error.status, &String::from_utf8_lossy(&error.body)) {
            return false;
        }
        let inner = self.read();
        let Some(current) = inner.creds.iter().find(|c| c.id == refused.id) else {
            return false;
        };
        let token = effective_access_token(refused);
        if current.disabled
            || self.registered(&current.id).registration != registration
            || token.is_empty()
            || effective_access_token(current) != token
            || credentials_changed(refused, current)
        {
            return false;
        }
        self.control
            .selector()
            .upstream()
            .reject_tokens(&current.id, &token_fingerprint(current));
        true
    }

    /// Whether `c`'s tokens were refused for good (ck-quota `Upstream::tokens_rejected`).
    pub fn tokens_rejected(&self, c: &Credential) -> bool {
        self.grant_blocks(c) || self.tokens_refused(c)
    }

    fn tokens_refused(&self, c: &Credential) -> bool {
        self.control
            .selector()
            .upstream()
            .tokens_rejected_for(&c.id, &token_fingerprint(c))
    }

    /// The IDs in `snapshot` whose tokens were refused for good.
    #[expect(
        dead_code,
        reason = "called by the credential refresh and management code still to be migrated (L5, L10)"
    )]
    fn rejected_ids(&self, snapshot: &[Arc<Credential>]) -> std::collections::HashSet<String> {
        snapshot
            .iter()
            .filter(|c| self.tokens_refused(c) || self.grant_blocks(c))
            .map(|c| c.id.clone())
            .collect()
    }

    /// Clears every cooldown and affinity binding of one credential (Go `ResetQuota`).
    /// Returns the model keys that were cooling.
    pub fn reset_cooldown(&self, id: &str) -> Vec<String> {
        let models = self.control.selector().reset(id);
        if !models.is_empty() {
            self.persist_cooldowns();
        }
        models
    }

    /// Resolves after the next change to the credential set or any credential.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// [`Self::apply_patch`] for a token refresh that started under `fence`'s
    /// registration: refused (`NotFound`) once the credential's ID was registered again
    /// (Go's `RegistrationEpoch` check). When `rotated` says the
    /// candidate replaces the tokens, its time is recorded with memory publication,
    /// before any scan can see the new revision without it (Go `LastRefreshedAt`).
    /// `rotated` is a pure comparison of the prepared candidate, not an after-commit
    /// command hook; it runs without memory locks, before persistence.
    pub(crate) fn apply_refresh(
        &self,
        id: &str,
        expected_revision: u64,
        fence: RefreshFence,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
        rotated: impl FnOnce(&Credential) -> bool,
    ) -> Result<(Arc<Credential>, bool), PatchError> {
        let before = self.get(id).ok_or(PatchError::NotFound)?;
        let mut after = before.as_ref().clone();
        patch.apply(&mut after.metadata);
        after.refresh_derived();
        let changes_tokens = credentials_changed(&before, &after);
        // Only post-prepare token results may bypass failed publication admission.
        let mut command = Some(if changes_tokens {
            self.granted_command()?
        } else {
            self.credential_command()?
        });
        self.apply_patch_admitted(&mut command, (id, expected_revision), Some(fence), patch, edit, rotated)
    }

    /// Go `updateInternal` for a Codex refresh of `original`, run while the caller holds
    /// the file's credential lock. Refused (`NotFound`) once the ID was registered again since
    /// `registered`. When the credential version moved or the credentials changed since
    /// `original` and no refreshed partition still holds a version `patch` may be applied
    /// over (Go `CanApplyTo`), the refresh is discarded with no side effect. Otherwise
    /// `patch` is applied to the file as it is now, written with legacy keys renamed (Go
    /// `PersistCodexAuthFile`), and that document published as the credential's
    /// metadata, with its proxy, its time is recorded as [`Self::apply_refresh`] records it,
    /// and new tokens clear unauthorized cooldowns. Blocking.
    fn admit_codex_refresh(
        &self,
        original: &Credential,
        registered: Registered,
        patch: &ck_provider::codex_refresh::RefreshPatch,
    ) -> Result<RefreshAdmission, PatchError> {
        let id = original.id.as_str();
        let mut command = Some(self.credential_command()?);
        let committed = loop {
            let revision = self.get(id).ok_or(PatchError::NotFound)?.revision;
            let mut discarded = None;
            // The registration and version are checked here, not by the writer: a
            // moved version is a discard decision, not an edit to retry on. The
            // writer's gate holds off registrations, its lock this credential's writes.
            let admitted = self.write_admitted(
                &mut command,
                (id, revision),
                None,
                false,
                |current, command| {
                    let now = self.registered(id);
                    if now.registration != registered.registration {
                        return Err(PatchError::NotFound);
                    }
                    let moved = now.credential_version != registered.credential_version;
                    if (moved || credentials_changed(original, current)) && !patch.can_apply_to(&current.metadata) {
                        discarded = Some(current.clone());
                        return Ok(None);
                    }
                    let Source::File(path) = &current.source else {
                        return Err(PatchError::ConfigBacked);
                    };
                    let out = save_codex_refresh(command.as_mut().ok_or(PatchError::ConfigBacked)?, path, patch)?;
                    let Ok(Value::Object(metadata)) = serde_json::from_slice::<Value>(&out) else {
                        unreachable!("Go's encoding of a JSON object");
                    };
                    let mut next = Credential::clone(current);
                    next.metadata = metadata;
                    next.refresh_derived();
                    publish_metadata_proxy(&mut next);
                    Ok(Some((None, out, next)))
                },
                |inner, index, bytes, mut next| {
                    inner.generation += 1;
                    next.revision = inner.generation;
                    self.note_provenance(&next.id, next.revision, sha256(bytes), None);
                    let next = Arc::new(next);
                    self.register(std::slice::from_ref(&inner.creds[index]), std::slice::from_ref(&next));
                    if credentials_changed(original, &next) {
                        self.unauthorized
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .refreshed
                            .insert(id.to_owned(), (next.revision, Instant::now()));
                    }
                    Arc::make_mut(&mut inner.creds)[index] = next;
                    inner.epoch += 1;
                    self.changed.send_replace(());
                    inner.creds[index].clone()
                },
            );
            match admitted {
                // Edited in memory meanwhile: decide again on the edit.
                Err(PatchError::Stale { .. }) => continue,
                Ok(None) => {
                    let current = discarded.expect("only a discard writes nothing");
                    return Ok(RefreshAdmission::Discarded(current));
                }
                other => break other?.expect("checked above"),
            }
        };
        if credentials_changed(original, &committed) {
            self.recover_unauthorized(id);
        }
        Ok(RefreshAdmission::Committed(committed))
    }

    /// Changes whenever the credential set or any credential changes.
    pub fn epoch(&self) -> u64 {
        self.read().epoch
    }

    /// Attempts finished so far, by outcome.
    pub fn stats(&self) -> AttemptStats {
        let get = |i: usize| self.stats[i].load(Ordering::Relaxed);
        AttemptStats {
            success: get(0),
            failure: get(1),
            cancelled: get(2),
        }
    }

    /// The store's half of one attempt's result (old `record_model`, 546ca49d
    /// runtime/state.rs:2667-2756): the outcome counters and activity, then, while the
    /// credential is still at the revision the attempt used, `select` (the flow's
    /// [`ck_data_control::select::Selector::record`], old `record_dispatched` and
    /// `session_result`), the 401 that schedules a background Codex refresh, the cooldown
    /// persistence when this credential's records changed, and the credential's
    /// normalization. Go's error event (`publishErrorEvent`) is published by the request
    /// log's owner, not here.
    pub fn record_result(self: &Arc<Self>, credential: &Arc<Credential>, outcome: &Outcome, select: impl FnOnce()) {
        let slot = match outcome {
            Outcome::Success => 0,
            Outcome::Failure(_) | Outcome::Neutral(_) => 1,
            Outcome::Cancelled => 2,
        };
        self.stats[slot].fetch_add(1, Ordering::Relaxed);
        if !matches!(outcome, Outcome::Cancelled) {
            self.note_activity(&credential.id, matches!(outcome, Outcome::Success));
        }
        let inner = self.read();
        // Outcomes from credentials deleted/re-created during an attempt must not
        // poison the replacement. Metadata edits likewise invalidate stale results.
        if !inner
            .creds
            .iter()
            .any(|c| c.id == credential.id && c.revision == credential.revision)
        {
            return;
        }
        let (now, wall) = (self.now(), self.wall());
        let persist = self
            .cooldown_dir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        let upstream = self.control.selector().upstream();
        let before = persist.then(|| upstream.records(&credential.id, &credential.provider, now, wall));
        select();
        // Go MarkResult: a 401 that cools the credential schedules a background
        // refresh of the rejected token (feb63984; the runtime checks for a refresh
        // credential). A forced cooldown counts even on a request-scoped 401.
        // ponytail: Codex only for now; other providers (Claude's included) still
        // refresh after a 401 inline only, until the post-replay port.
        let rejected = matches!(outcome, Outcome::Failure(failure)
            if credential.provider == "codex" && names_unauthorized(failure) && failure.action.cooldown);
        // Go MarkResult persists only when this credential's cooldown records changed.
        let changed =
            before.is_some_and(|before| before != upstream.records(&credential.id, &credential.provider, now, wall));
        // Keep the revision read locked through publication of its pending marker so
        // a late outcome cannot overwrite a replacement's 401.
        if rejected {
            let mut state = self.unauthorized.lock().unwrap_or_else(PoisonError::into_inner);
            let revision = credential.revision;
            // Go sets `NextRefreshAfter` only when none is pending.
            if state.pending.get(&credential.id).is_none_or(|(r, _)| *r != revision) {
                state.pending.insert(credential.id.clone(), (revision, now));
                self.unauthorized_noted.send_replace(());
            }
        }
        drop(inner);
        if changed {
            self.persist_cooldowns();
        }
        self.queue_persist_credential(credential);
    }

    /// Serializes preparation of one credential across concurrent requests.
    pub fn prepare_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.prepare_locks.lock().unwrap_or_else(PoisonError::into_inner);
        locks.entry(id.to_owned()).or_default().clone()
    }

    /// Applies a metadata change if the credential is still at `expected_revision`.
    /// File-backed credentials are written atomically (0600) before memory changes.
    /// Blocking: call from `spawn_blocking` in async code.
    pub fn apply_patch(
        &self,
        id: &str,
        expected_revision: u64,
        patch: &MetadataPatch,
    ) -> Result<Arc<Credential>, PatchError> {
        self.apply_patch_with(id, expected_revision, None, patch, |_| {})
    }

    /// [`Self::apply_patch`], with `edit` applied to the credential before it is
    /// published (fields outside the document),
    /// and a token refresh's `fence` ([`Self::apply_refresh`]).
    fn apply_patch_with(
        &self,
        id: &str,
        expected_revision: u64,
        fence: Option<RefreshFence>,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
    ) -> Result<Arc<Credential>, PatchError> {
        let mut command = Some(self.credential_command()?);
        self.apply_patch_admitted(&mut command, (id, expected_revision), fence, patch, edit, |_| false)
            .map(|(credential, _)| credential)
    }

    fn apply_patch_admitted(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        (id, expected_revision): (&str, u64),
        fence: Option<RefreshFence>,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
        rotated: impl FnOnce(&Credential) -> bool,
    ) -> Result<(Arc<Credential>, bool), PatchError> {
        let committed = self.write_admitted(
            command,
            (id, expected_revision),
            fence.as_ref().map(|f| f.registered),
            false,
            |current, _command| {
                if patch.remove.iter().any(|k| k == "type")
                    || patch
                        .set
                        .get("type")
                        .is_some_and(|t| t.as_str() != Some(current.provider.as_str()))
                {
                    return Err(PatchError::TypeIsImmutable);
                }
                let Source::File(path) = &current.source else {
                    return Err(PatchError::ConfigBacked);
                };
                let mut next = Credential::clone(current);
                if let Some(command) = _command.as_ref().filter(|command| command.preserves_source(path)) {
                    let bytes = command
                        .read(path)
                        .map_err(|e| PatchError::Io(e.to_string()))?
                        .ok_or(PatchError::NotFound)?;
                    next.metadata = serde_json::from_slice(&bytes).map_err(|e| PatchError::Io(e.to_string()))?;
                }
                patch.apply(&mut next.metadata);
                next.refresh_derived();
                edit(&mut next);
                // Go `FileTokenStore.Save` always records the disabled state.
                next.metadata.insert("disabled".into(), Value::Bool(next.disabled));
                // Go's `json.NewEncoder(f).Encode`: compact JSON and a newline.
                let mut bytes = serde_json::to_vec(&next.metadata).map_err(|e| PatchError::Io(e.to_string()))?;
                bytes.push(b'\n');
                let basis = if _command.as_ref().is_some_and(|command| command.preserves_source(path)) {
                    GoValue::parse(&bytes).map(|doc| (doc, true))
                } else {
                    self.patched_doc(current, path, patch, next.disabled)
                };
                let rotated = rotated(&next);
                Ok(Some((Some(path.clone()), bytes, (next, basis, rotated))))
            },
            |inner, index, bytes, (mut next, basis, rotated)| {
                inner.generation += 1;
                next.revision = inner.generation;
                // The written bytes are serde's, not Go's: a later management save takes
                // its numbers from `doc`, Go's metadata after the refresh, or refuses.
                match basis {
                    Some((doc, loaded)) => {
                        let provenance = Provenance {
                            revision: next.revision,
                            sha256: sha256(bytes),
                            doc: Some(Arc::new(doc)),
                            loaded,
                        };
                        self.provenance
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(next.id.clone(), provenance);
                    }
                    None => {
                        self.provenance
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&next.id);
                    }
                }
                let next = Arc::new(next);
                self.register(std::slice::from_ref(&inner.creds[index]), std::slice::from_ref(&next));
                if rotated {
                    self.unauthorized
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .refreshed
                        .insert(id.to_owned(), (next.revision, Instant::now()));
                }
                Arc::make_mut(&mut inner.creds)[index] = next;
                inner.epoch += 1;
                self.changed.send_replace(());
                (inner.creds[index].clone(), rotated)
            },
        )?;
        Ok(committed.expect("apply_patch always writes"))
    }

    /// Go 8a01bc02 (`persistLocked`): writes a file-backed credential with `inner`
    /// unlocked, so a slow disk never stalls selection or reads of other credentials.
    /// `prepare` sees the credential at `expected_revision` (`Stale` otherwise) and
    /// returns the file to write (`None` to write nothing) and the bytes, or `None` for
    /// nothing to do; `publish` then
    /// puts the result in place under the write lock. The credential's write lock and
    /// the reload gate (shared) are held throughout, so neither another write of it nor
    /// a set replacement can land between the write and its publication. A publication
    /// that touches another credential (an identity change) passes `exclusive` and holds
    /// the gate exclusively instead, so no write of any credential is in flight. A token
    /// refresh passes what it started under: it is refused (`NotFound`) once the
    /// credential's ID was registered again, before anything is merged, and meets a
    /// credential version moved since as an edit (`Stale`).
    fn write_unlocked<T, R>(
        &self,
        id: &str,
        expected_revision: u64,
        registered: Option<Registered>,
        exclusive: bool,
        prepare: impl FnOnce(
            &Arc<Credential>,
            &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        ) -> Result<Option<(Option<std::path::PathBuf>, Vec<u8>, T)>, PatchError>,
        publish: impl FnOnce(&mut Inner, usize, &[u8], T) -> R,
    ) -> Result<Option<R>, PatchError> {
        let mut command = Some(self.credential_command()?);
        self.write_admitted(
            &mut command,
            (id, expected_revision),
            registered,
            exclusive,
            prepare,
            publish,
        )
    }

    fn write_admitted<T, R>(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        (id, expected_revision): (&str, u64),
        registered: Option<Registered>,
        exclusive: bool,
        prepare: impl FnOnce(
            &Arc<Credential>,
            &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        ) -> Result<Option<(Option<std::path::PathBuf>, Vec<u8>, T)>, PatchError>,
        publish: impl FnOnce(&mut Inner, usize, &[u8], T) -> R,
    ) -> Result<Option<R>, PatchError> {
        // Acquired once, before the check and the write: re-taking the gate while holding
        // it can deadlock behind a waiting reload.
        let lock = (!exclusive).then(|| {
            let mut locks = self.write_locks.lock().unwrap_or_else(PoisonError::into_inner);
            locks.entry(id.to_owned()).or_default().clone()
        });
        let _gate = if exclusive {
            (None, Some(self.reload.write().unwrap_or_else(PoisonError::into_inner)))
        } else {
            (Some(self.reload.read().unwrap_or_else(PoisonError::into_inner)), None)
        };
        let _own = lock.as_ref().map(|l| l.lock().unwrap_or_else(PoisonError::into_inner));
        let current = self
            .read()
            .creds
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .ok_or(PatchError::NotFound)?;
        // Go `updateInternal`: "stale registration epoch" for a refresh, ahead of the
        // revision check. The gate holds off every set replacement.
        if let Some(registered) = registered {
            let now = self.registered(id);
            if now.registration != registered.registration {
                return Err(PatchError::NotFound);
            }
            if now.credential_version != registered.credential_version {
                return Err(PatchError::Stale {
                    current: current.revision,
                });
            }
        }
        if current.revision != expected_revision {
            return Err(PatchError::Stale {
                current: current.revision,
            });
        }
        let Some((path, bytes, value)) = prepare(&current, command)? else {
            return Ok(None);
        };
        if let Some(path) = path {
            if self.grant_blocks(&current) && !command.as_ref().is_some_and(|command| command.preserves_source(&path)) {
                return Err(PatchError::Io(
                    "credential source requires recovery adoption before editing".into(),
                ));
            }
            if let Some(command) = command.as_mut() {
                command.defer_grant_publication();
            }
            self.save_document(command, &path, &bytes)?;
            // Required projections can take reload.write and re-admit held results.
            // Retention precedes releasing these guards; publication never runs under them.
            if command.as_ref().is_some_and(|command| command.is_grant()) {
                drop(_own);
                drop(_gate);
                let command = command.as_mut().unwrap();
                command
                    .resolve_grant_publication()
                    .map_err(|e| PatchError::Io(e.to_string()))?;
                command.restore(&path).map_err(|e| PatchError::Io(e.to_string()))?;
                let _gate = if exclusive {
                    (None, Some(self.reload.write().unwrap_or_else(PoisonError::into_inner)))
                } else {
                    (Some(self.reload.read().unwrap_or_else(PoisonError::into_inner)), None)
                };
                let _own = lock.as_ref().map(|l| l.lock().unwrap_or_else(PoisonError::into_inner));
                let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
                let index = inner
                    .creds
                    .iter()
                    .position(|c| c.id == id && c.revision == expected_revision)
                    .ok_or(PatchError::NotFound)?;
                if registered.is_some_and(|registered| self.registered(id) != registered) {
                    return Err(PatchError::NotFound);
                }
                return Ok(Some(publish(&mut inner, index, &bytes, value)));
            }
        }
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        // Every other change to this credential waits on the locks held here.
        let index = inner
            .creds
            .iter()
            .position(|c| c.id == id && c.revision == expected_revision)
            .ok_or(PatchError::NotFound)?;
        Ok(Some(publish(&mut inner, index, &bytes, value)))
    }

    /// Replaces a config-backed or runtime-only credential in memory if it is still at
    /// `expected_revision`: Go's `Manager.Update` never persists config API keys (the
    /// next config publish re-synthesizes them) or `runtime_only` auths. `NotFound`
    /// unless `next.id` names such a credential.
    pub fn replace_config_backed(
        &self,
        next: Credential,
        expected_revision: u64,
    ) -> Result<Arc<Credential>, PatchError> {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let generation = inner.generation + 1;
        let index = inner
            .creds
            .iter()
            .position(|c| c.id == next.id && matches!(c.source, Source::Config { .. } | Source::Runtime))
            .ok_or(PatchError::NotFound)?;
        let slot = &inner.creds[index];
        if slot.revision != expected_revision {
            return Err(PatchError::Stale { current: slot.revision });
        }
        let mut next = next;
        next.source = slot.source.clone();
        next.revision = generation;
        let committed = Arc::new(next);
        self.register(std::slice::from_ref(slot), std::slice::from_ref(&committed));
        let cleared = self.clear_replaced_unauthorized(std::slice::from_ref(slot), std::slice::from_ref(&committed));
        Arc::make_mut(&mut inner.creds)[index] = committed.clone();
        inner.generation = generation;
        // Registrations depend on the credential (prefix, models): invalidate the
        // registry cache like `apply_patch` does.
        inner.epoch += 1;
        self.changed.send_replace(());
        drop(inner);
        if cleared {
            self.persist_cooldowns();
        }
        // Go `Manager.Update` clears the cooldowns of an auth it stores disabled (or
        // with cooling off), so a later re-enable routes to it at once.
        self.clear_disabled_cooldowns();
        Ok(committed)
    }

    /// Go `Manager.Modify` for an auth file: while `id` is still at `expected_revision`,
    /// writes `bytes` to its file and puts `next` (the credential re-synthesized from
    /// those bytes, possibly under a new provider or ID; `None` drops it) in its place.
    /// One write lock covers the check, the file and the swap, so a concurrent token
    /// refresh ([`Self::apply_patch`]) lands either before (`Stale`) or after, never
    /// under it, and nothing else in the set is re-read or replaced.
    pub fn replace_file_backed(
        &self,
        id: &str,
        expected_revision: u64,
        bytes: &[u8],
        next: Option<Credential>,
    ) -> Result<(), PatchError> {
        let commit = Commit {
            bytes: bytes.to_vec(),
            write: true,
            disk: None,
            doc: None,
        };
        self.commit_file_backed(id, expected_revision, commit, next)
    }

    /// [`Self::replace_file_backed`] for a management save ([`Commit`]): the file check
    /// and the optional write run under the same lock and revision check, and the new
    /// revision records the save's [`Provenance`].
    pub fn commit_file_backed(
        &self,
        id: &str,
        expected_revision: u64,
        commit: Commit,
        next: Option<Credential>,
    ) -> Result<(), PatchError> {
        let mut command = Some(self.credential_command()?);
        self.commit_file_backed_admitted(&mut command, id, expected_revision, commit, next)
    }

    pub(crate) fn commit_file_backed_admitted(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        id: &str,
        expected_revision: u64,
        commit: Commit,
        next: Option<Credential>,
    ) -> Result<(), PatchError> {
        let Commit {
            bytes,
            write,
            disk,
            doc,
        } = commit;
        // A new ID can replace another credential, whose own write lock is not held here.
        let exclusive = next.as_ref().is_some_and(|n| n.id != id);
        let removed = self.write_admitted(
            command,
            (id, expected_revision),
            None,
            exclusive,
            |current, command| {
                let Source::File(path) = &current.source else {
                    return Err(PatchError::ConfigBacked);
                };
                let command = command.as_mut().ok_or(PatchError::ConfigBacked)?;
                if !command.is_grant() && self.grant_blocks(current) {
                    return Err(PatchError::Io(
                        "credential source requires recovery adoption before editing".into(),
                    ));
                }
                let (bytes, expected) = if write {
                    (bytes, disk)
                } else {
                    let original = command
                        .read(path)
                        .map_err(|e| PatchError::Io(e.to_string()))?
                        .ok_or(PatchError::NotFound)?;
                    let expected = disk.or_else(|| Some(Some(sha256(&original))));
                    (original, expected)
                };
                let saved = match expected {
                    Some(expected) => command.save_checked(path, &bytes, Some(expected)),
                    None => command.save(path, &bytes).map(|()| true),
                }
                .map_err(|e| PatchError::Io(e.to_string()))?;
                if !saved {
                    return Err(PatchError::Stale {
                        current: current.revision,
                    });
                }
                let held = Some(sha256(&bytes));
                // The SQL acknowledgement already happened, even for write=false.
                Ok(Some((None, bytes, (next, held))))
            },
            |inner, index, _, (next, held)| {
                let before = inner.creds.clone();
                let previous = Arc::make_mut(&mut inner.creds).remove(index);
                self.provenance
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&previous.id);
                if let Some(mut next) = next {
                    inner.generation += 1;
                    next.revision = inner.generation;
                    if let Some(held) = held {
                        self.note_provenance(&next.id, next.revision, held, doc);
                    }
                    Arc::make_mut(&mut inner.creds).retain(|c| c.id != next.id);
                    let at = index.min(inner.creds.len());
                    Arc::make_mut(&mut inner.creds).insert(at, Arc::new(next));
                }
                self.register(&before, &inner.creds);
                self.clear_replaced_unauthorized(&before, &inner.creds);
                inner.epoch += 1;
                self.changed.send_replace(());
                self.reconcile_selection(&inner.creds);
                removed_ids(&[previous], &inner.creds)
            },
        )?;
        self.close_sessions(removed.unwrap_or_default());
        self.clear_disabled_cooldowns();
        self.persist_cooldowns();
        Ok(())
    }

    /// Go's metadata after `patch` (a token refresh) lands on `current`: Go's refresh
    /// changes only the patched keys of the auth it holds. From a save, that is the saved
    /// document with the patched values as Go holds them; from a load, the loaded text
    /// (while `path` still holds it) with the patched values as written, `true`. `None`
    /// when neither is known.
    fn patched_doc(
        &self,
        current: &Credential,
        path: &std::path::Path,
        patch: &MetadataPatch,
        disabled: bool,
    ) -> Option<(GoValue, bool)> {
        let prior = self
            .provenance(&current.id)
            .filter(|p| p.revision == current.revision)?;
        let (base, loaded) = match prior.doc {
            Some(doc) => (GoValue::clone(&doc), prior.loaded),
            None => {
                let bytes = self
                    .credential_backend()
                    .read(path)
                    .ok()
                    .flatten()
                    .filter(|b| sha256(b) == prior.sha256)?;
                (GoValue::parse(&bytes)?, true)
            }
        };
        let mut doc = base.into_object().ok()?;
        for key in &patch.remove {
            doc.remove(key);
        }
        for (key, value) in &patch.set {
            doc.insert(key.clone(), go_typed(value, loaded));
        }
        doc.insert("disabled".into(), GoValue::Bool(disabled));
        Some((GoValue::Object(doc), loaded))
    }

    /// The [`Provenance`] of credential `id`, if one is known.
    pub fn provenance(&self, id: &str) -> Option<Provenance> {
        self.provenance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    fn note_provenance(&self, id: &str, revision: u64, sha256: [u8; 32], doc: Option<Arc<GoValue>>) {
        self.provenance.lock().unwrap_or_else(PoisonError::into_inner).insert(
            id.to_owned(),
            Provenance {
                revision,
                sha256,
                doc,
                loaded: false,
            },
        );
    }

    /// Records that the current file credentials were loaded from the bytes `read`
    /// hashed (an auth-folder scan's [`AuthScan::read`]). A credential whose recorded
    /// save already holds those bytes at its revision keeps that save's document.
    ///
    /// [`AuthScan::read`]: ck_provider::credentials::AuthScan
    pub fn note_loaded(&self, read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>) {
        let creds = self.snapshot();
        let mut provenance = self.provenance.lock().unwrap_or_else(PoisonError::into_inner);
        provenance.retain(|id, _| creds.iter().any(|c| c.id == *id));
        for c in creds.iter() {
            let Source::File(path) = &c.source else { continue };
            let Some(&hash) = read.get(path) else { continue };
            let same = provenance
                .get(&c.id)
                .is_some_and(|p| p.revision == c.revision && p.sha256 == hash);
            if !same {
                provenance.insert(
                    c.id.clone(),
                    Provenance {
                        revision: c.revision,
                        sha256: hash,
                        doc: None,
                        loaded: false,
                    },
                );
            }
        }
    }

    /// Go `Service.removeAuth` (1e37b52b): a credential that left the set ends only the
    /// upstream WebSocket sessions it serves. Runs with the set's locks released.
    fn close_sessions(&self, removed: Vec<String>) {
        if let Some(close) = self.session_closer.get() {
            for id in removed {
                close(&id);
            }
        }
    }

    /// Replaces the credential set (watcher reload, management import/delete). Unchanged
    /// credentials keep their revision; new and changed ones get fresh revisions.
    pub fn reconcile(&self, credentials: Vec<Credential>) {
        self.reconcile_scanned(credentials, &std::collections::BTreeMap::new());
    }

    /// Reconciles a scan of canonical documents. A scanned credential replaces the
    /// current one only while SQLite still holds the scanned bytes, so a concurrent
    /// refresh or management save cannot be undone. Returns rejected source paths.
    pub fn reconcile_scanned(
        &self,
        credentials: Vec<Credential>,
        read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>,
    ) -> Vec<std::path::PathBuf> {
        self.reconcile_publication(credentials, read, None)
    }
    pub(crate) fn reconcile_publication(
        &self,
        mut credentials: Vec<Credential>,
        read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>,
        config: Option<(Arc<Config>, Arc<Rules>)>,
    ) -> Vec<std::path::PathBuf> {
        use sha2::{Digest, Sha256};
        let reload = self.reload.write().unwrap_or_else(PoisonError::into_inner);
        // A credential this scan synthesized has no revision yet; one kept for an
        // incomplete file is the store's own record, not built from `read`.
        let built: std::collections::HashSet<std::path::PathBuf> = credentials
            .iter()
            .filter(|c| c.revision == 0)
            .filter_map(|c| match &c.source {
                Source::File(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        let mut rejected = Vec::new();
        if !read.is_empty() {
            let current = self.snapshot();
            let by_id: HashMap<&str, &Arc<Credential>> = current.iter().map(|c| (c.id.as_str(), c)).collect();
            for cred in &mut credentials {
                let Source::File(path) = &cred.source else { continue };
                let Some(seen) = read.get(path) else { continue };
                let Some(&existing) = by_id.get(cred.id.as_str()) else {
                    continue;
                };
                if unchanged(existing, cred) {
                    continue;
                }
                let on_disk = self
                    .credential_backend()
                    .read(path)
                    .ok()
                    .flatten()
                    .filter(|data| !data.is_empty())
                    .map(|data| Sha256::digest(&data).into());
                if on_disk.as_ref() != Some(seen) {
                    rejected.push(path.clone());
                    *cred = Credential::clone(existing);
                }
            }
        }
        let cooldown = config.as_ref().and_then(|(config, rules)| {
            let dir = super::config_publication::cooldown_dir(config);
            let previous = self.cooldown_dir.read().unwrap_or_else(PoisonError::into_inner).clone();
            (previous != dir).then(|| {
                if previous.is_some() {
                    self.persist_cooldowns_using(rules);
                }
                let records = dir.as_ref().and_then(|_| self.load_cooldowns());
                (dir, records)
            })
        });
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let inner = &mut *guard;
        // Install under the epoch fence. Restore against the old registrations, so
        // credential replacement can still clear an old token's restored 401 below.
        if let Some((config, rules)) = config {
            self.install_config(config, rules.clone());
            if let Some((dir, records)) = cooldown {
                *self.cooldown_dir.write().unwrap_or_else(PoisonError::into_inner) = dir;
                if let Some(records) = records {
                    self.restore_cooldown_records(&records, &inner.creds, &rules);
                }
            }
        }
        let mut next = Vec::with_capacity(credentials.len());
        let mut by_id = HashMap::with_capacity(inner.creds.len());
        for c in inner.creds.iter() {
            by_id.entry(c.id.as_str()).or_insert(c);
        }
        for mut cred in credentials {
            match by_id.get(cred.id.as_str()).filter(|c| unchanged(c, &cred)) {
                Some(&existing) => next.push(existing.clone()),
                None => {
                    inner.generation += 1;
                    cred.revision = inner.generation;
                    next.push(Arc::new(cred));
                }
            }
        }
        // Runtime-only credentials (relay sessions) have no file or config entry; they
        // stay until their session ends.
        let runtime: Vec<_> = inner
            .creds
            .iter()
            .filter(|c| c.source == Source::Runtime && !next.iter().any(|n| n.id == c.id))
            .cloned()
            .collect();
        next.extend(runtime);
        let removed = removed_ids(&inner.creds, &next);
        self.register(&inner.creds, &next);
        self.clear_replaced_unauthorized(&inner.creds, &next);
        inner.creds = Arc::new(next);
        inner.epoch += 1;
        self.reconcile_selection(&inner.creds);
        self.changed.send_replace(());
        drop(guard);
        // Under the gate still: no save lands between the scan's publication and this.
        let mut loaded = read.clone();
        loaded.retain(|path, _| built.contains(path) && !rejected.contains(path));
        self.note_loaded(&loaded);
        drop(reload);
        self.close_sessions(removed);
        self.clear_disabled_cooldowns();
        self.persist_cooldowns();
        rejected
    }

    /// Adds a runtime-only credential (Go's auth add for a `/v1/ws` relay session)
    /// unless one with its ID is already active. Additive API for the relay route.
    pub fn add_runtime(&self, mut credential: Credential) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if inner.creds.iter().any(|c| c.id == credential.id && !c.disabled) {
            return false;
        }
        let before = inner.creds.clone();
        Arc::make_mut(&mut inner.creds).retain(|c| c.id != credential.id);
        inner.generation += 1;
        credential.revision = inner.generation;
        Arc::make_mut(&mut inner.creds).push(Arc::new(credential));
        self.register(&before, &inner.creds);
        inner.epoch += 1;
        self.changed.send_replace(());
        self.reconcile_selection(&inner.creds);
        true
    }

    /// Removes a credential when its relay session ends (Go's auth delete). Additive
    /// API for the relay route.
    pub fn remove_runtime(&self, id: &str) {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let before = inner.creds.clone();
        Arc::make_mut(&mut inner.creds).retain(|c| !(c.id == id && c.source == Source::Runtime));
        if inner.creds.len() == before.len() {
            return;
        }
        self.register(&before, &inner.creds);
        inner.epoch += 1;
        self.changed.send_replace(());
        self.reconcile_selection(&inner.creds);
    }

    pub(crate) fn observed_epoch(&self, epoch: u64) -> bool {
        self.inner.try_read().is_ok_and(|inner| inner.epoch == epoch)
    }

    pub(crate) fn observed_slot(&self, epoch: u64, selected: &Arc<Credential>) -> Option<u32> {
        let inner = self.inner.try_read().ok()?;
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

impl CredentialStore {
    fn note_activity(&self, id: &str, success: bool) {
        let bucket = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64 / RECENT_BUCKET_SECONDS);
        let mut all = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = all.entry(id.to_owned()).or_default();
        if success {
            entry.success += 1;
        } else {
            entry.failed += 1;
        }
        match entry.recent.last_mut() {
            Some(last) if last.0 == bucket => {
                if success {
                    last.1 += 1;
                } else {
                    last.2 += 1;
                }
            }
            _ => entry.recent.push((bucket, u64::from(success), u64::from(!success))),
        }
        entry.recent.retain(|(b, _, _)| bucket - b < RECENT_BUCKETS as i64);
    }

    /// Counters for one credential; zero when it has served nothing yet.
    pub fn activity(&self, id: &str) -> CredentialActivity {
        self.activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// Clears the cooldowns of one credential (Go `Manager.ResetQuota`); returns the
    /// model keys that were cooling.
    pub fn reset_cooldowns(&self, id: &str) -> Vec<String> {
        let upstream = self.control.selector().upstream();
        let had = !upstream.cooldowns_of(id, self.now()).is_empty();
        let models = upstream.reset_cooldowns(id);
        if had {
            // Go `ResetQuota` persists the cleared state.
            self.persist_cooldowns();
        }
        models
    }

    /// The recovery Go runs after a token refresh and after `BindCodexSIWC` saves a
    /// binding: an enabled credential's unauthorized cooldowns are cleared and persisted,
    /// live quota blocks stay. Go also forgets the rejected access token; here a pending
    /// unauthorized refresh keys on the revision, which the new tokens replaced.
    pub fn recover_unauthorized(&self, id: &str) {
        if self.get(id).is_none_or(|c| c.disabled) {
            return;
        }
        let cleared = self
            .control
            .selector()
            .upstream()
            .clear_unauthorized(id, Instant::now());
        if cleared {
            self.persist_cooldowns();
        }
    }
}

pub(crate) fn credentials_changed(a: &Credential, b: &Credential) -> bool {
    let text = |c: &Credential, keys: &[&str]| {
        keys.iter()
            .find_map(|k| {
                c.metadata
                    .get(*k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_default()
            .to_owned()
    };
    let siwc = |c: &Credential, key: &str| {
        c.metadata
            .get("siwc")
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .map_or("", str::trim)
            .to_owned()
    };
    let api_key = |c: &Credential| {
        c.attributes
            .get("api_key")
            .filter(|k| !k.is_empty())
            .cloned()
            .unwrap_or_else(|| text(c, &["api_key"]))
    };
    // Go `parseBoolAny`.
    let parse_bool = |s: &str| match s.trim() {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    };
    let use_siwc = |c: &Credential| {
        let value = c.metadata.get("use_siwc")?;
        value
            .as_bool()
            .or_else(|| parse_bool(value.as_str()?))
            .or_else(|| value.as_f64().map(|n| n != 0.0))
    };
    // Go `authAccessToken`: the token requests use, which follows `IsCodexUseSIWC` (a
    // true attribute, else the file's flag).
    let effective_access_token = |c: &Credential| {
        let attribute = c.attributes.get("use_siwc").and_then(|v| parse_bool(v)) == Some(true);
        if attribute || use_siwc(c) == Some(true) {
            siwc(c, "access_token")
        } else {
            text(c, &["access_token", "accessToken"])
        }
    };
    effective_access_token(a) != effective_access_token(b)
        || [
            &["access_token", "accessToken"][..],
            &["refresh_token", "refreshToken"],
            &["id_token", "idToken"],
        ]
        .iter()
        .any(|keys| text(a, keys) != text(b, keys))
        || api_key(a) != api_key(b)
        || ["access_token", "refresh_token", "id_token", "client_id"]
            .iter()
            .any(|k| siwc(a, k) != siwc(b, k))
        || use_siwc(a) != use_siwc(b)
}

/// Whether `next` would change nothing about the stored `current` (reconcile keeps
/// such a credential and its revision).
fn unchanged(current: &Credential, next: &Credential) -> bool {
    current.id == next.id
        && current.source == next.source
        && current.metadata == next.metadata
        && current.attributes == next.attributes
        && current.provider == next.provider
        && current.disabled == next.disabled
        && current.label == next.label
}

/// `json.Marshal` of the decoded map; `None` when it is not a JSON object. For
/// `refresh_write`, Go `refreshLocked`'s write after a grant: the document must be a
/// non-empty object and keys stay as written. Otherwise Go `PersistCodexAuthFile`'s: any
/// object, legacy keys renamed (Go `NormalizeCredentialMetadata`).
fn codex_patched(
    bytes: &[u8],
    patch: &ck_provider::codex_refresh::RefreshPatch,
    refresh_write: bool,
) -> Option<Vec<u8>> {
    // ponytail: the file is read through serde for the partition baselines, so one
    // holding invalid UTF-8 or a lone surrogate escape fails here (DIFFERENCES-FROM-GO.md).
    let target = match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(target)) if !(refresh_write && target.is_empty()) => target,
        _ => return None,
    };
    let mut doc = GoValue::parse_f64(bytes)?.into_object().ok()?;
    patch.apply(&target, &mut doc);
    if !refresh_write {
        let legacy: Vec<String> = doc
            .keys()
            .filter(|k| ck_provider::credential::canonical_metadata_key(k) != k.as_str())
            .cloned()
            .collect();
        for key in legacy {
            let value = doc.remove(&key).expect("listed above");
            doc.entry(ck_provider::credential::canonical_metadata_key(&key).to_owned())
                .or_insert(value);
        }
    }
    Some(GoValue::Object(doc).marshal())
}

/// Persists an admitted refresh under the document lock. SQLite failures abort admission.
fn save_codex_refresh(
    command: &mut crate::store::credential_store::CredentialCommand<'_>,
    path: &Path,
    patch: &ck_provider::codex_refresh::RefreshPatch,
) -> Result<Vec<u8>, PatchError> {
    let bytes = command
        .read(path)
        .map_err(|e| PatchError::Io(e.to_string()))?
        .ok_or(PatchError::NotFound)?;
    let out = codex_patched(&bytes, patch, false)
        .ok_or_else(|| PatchError::Io(format!("invalid credential JSON in {}", path.display())))?;
    command.save(path, &out).map_err(|e| PatchError::Io(e.to_string()))?;
    Ok(out)
}

/// A replacement returned to the caller is not necessarily the result of its refresh.
pub(crate) enum RefreshAdmission {
    /// Published as the credential.
    Committed(Arc<Credential>),
    /// Dropped, nothing changed: the credential as it is.
    Discarded(Arc<Credential>),
}

impl RefreshAdmission {
    pub(crate) fn credential(self) -> Arc<Credential> {
        match self {
            Self::Committed(c) | Self::Discarded(c) => c,
        }
    }
}

/// A credential's own proxy, published from its metadata (`proxy_url`, trimmed), or
/// none when the metadata has none (Go's canonical proxy merge).
fn publish_metadata_proxy(c: &mut Credential) {
    match c.str("proxy_url").map(str::trim).filter(|p| !p.is_empty()) {
        Some(proxy) => {
            let proxy = proxy.to_owned();
            c.attributes.insert("proxy_url".into(), proxy)
        }
        None => c.attributes.remove("proxy_url"),
    };
}

/// kinds (Go `nextRefreshCheckAt` skips `AuthKind() == apikey` for every provider).
/// The access token requests send (Go `authAccessToken`): a Sign in with ChatGPT
/// credential's own, else `access_token`, trimmed.
fn effective_access_token(c: &Credential) -> &str {
    if ck_provider::registry::dynamic::uses_siwc(c) {
        return ck_provider::codex_siwc::access_token(c);
    }
    c.str("access_token").map_or("", str::trim)
}
