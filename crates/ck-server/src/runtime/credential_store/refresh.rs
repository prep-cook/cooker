//! Single-flight explicit credential preparation and document-lock transactions.

use std::path::Path;
use std::sync::Arc;

use ck_config::Config;
use ck_provider::candidate::credentials_changed;
use ck_provider::credential::{Credential, MetadataPatch, Source};
use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::executors::Readiness;
use serde_json::{Map, Value};

use super::{CredentialStore, PatchError, QueuedRefresh, RefreshAdmission, RefreshFence, RefreshTrigger, Registered};
use crate::Runtime;

mod codex_file;
#[cfg(test)]
mod par_refresh_merge_tests;
mod request;
#[cfg(test)]
pub(crate) use codex_file::{lock_waited, read_locked_codex_file};
use codex_file::{refresh_codex_file, wait_codex_lock};

/// A credential grant owns the lock and completion independently of the caller.
#[derive(Clone, Default)]
pub(crate) struct CodexRefreshes {
    pub(crate) admission_closed: tokio_util::sync::CancellationToken,
    pub(crate) shutdown: tokio_util::sync::CancellationToken,
    pub(crate) tasks: tokio_util::task::TaskTracker,
}

type RegisteredCredential = (Arc<Credential>, Registered);
type LockedCredential = (std::fs::File, RegisteredCredential);

struct PrepareOptions {
    failed: Option<u64>,
    management: bool,
    refused: Option<Arc<Credential>>,
    queued: Option<QueuedRefresh>,
}

impl Runtime {
    /// The credential lock of the Codex file at `path`, for a write that is not a refresh
    /// (a management save), waited for as a refresh waits: shutdown stops the wait.
    pub(crate) async fn lock_codex_file(&self, path: &Path) -> Result<std::fs::File, String> {
        wait_codex_lock(path, &self.codex_refreshes.shutdown).await
    }

    /// A `management` refresh refreshes every Codex token partition (Go
    /// `IsForceRefreshContext`). `refused` is
    /// the credential as an upstream refused it with a 401: a refresh that then fails with
    /// invalid_grant records it ([`CredentialStore::reject_refused`]) before the
    /// preparation lock is released.
    pub(crate) async fn prepare_credential_with(
        &self,
        id: &str,
        cfg: &Arc<Config>,
        failed: Option<u64>,
        management: bool,
        refused: Option<&Credential>,
        queued: Option<QueuedRefresh>,
    ) -> Result<RefreshAdmission, ExecError> {
        let (guard, (current, registered)) = self.begin_preparation(id, management, queued).await?;
        match failed {
            Some(revision) if current.revision != revision && !self.store.grant_blocks(&current) => {
                return Ok(RefreshAdmission::Discarded(current));
            }
            Some(_) => {}
            None if self.executors.readiness(&current, cfg) == Readiness::Ready
                && !self.store.grant_blocks(&current) =>
            {
                return Ok(RefreshAdmission::Committed(current, None));
            }
            None => {}
        }
        let refused = refused.map(|c| Arc::new(c.clone()));
        let view = current.clone();
        // Go `CodexExecutor.Refresh` on a Codex credential file: one transaction, under
        // the file's credential lock, owned apart from the caller.
        if let Source::File(path) = &current.source
            && current.provider == "codex"
        {
            let mode = match failed {
                Some(_) if management => ck_provider::codex_refresh::RefreshMode::Management,
                Some(_) => ck_provider::codex_refresh::RefreshMode::Rejected,
                None => ck_provider::codex_refresh::RefreshMode::Due,
            };
            let refresher = self.executors.codex.refresher(&view, cfg);
            let file = path.clone();
            return refresh_codex_file(
                &self.codex_refreshes,
                self.store.clone(),
                refresher,
                guard,
                current,
                registered,
                view,
                file,
                mode,
                refused,
                queued.map(|queued| (queued, cfg.clone())),
            )
            .await;
        }
        self.prepare_other(
            cfg,
            guard,
            (current, registered),
            PrepareOptions {
                failed,
                management,
                refused,
                queued,
            },
        )
        .await
    }

    async fn begin_preparation(
        &self,
        id: &str,
        management: bool,
        queued: Option<QueuedRefresh>,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, RegisteredCredential), ExecError> {
        self.ensure_preparation_open(queued)?;
        // Owned: the commit below moves it into its blocking job, which a cancelled caller
        // cannot stop, so the lock covers the read through the commit either way.
        let lock = self.store.prepare_lock(id).lock_owned();
        let guard = if queued.is_some() {
            tokio::select! {
                biased;
                () = self.codex_refreshes.admission_closed.cancelled() => return Err(stale_refresh_reservation()),
                guard = lock => guard,
            }
        } else {
            lock.await
        };
        self.ensure_preparation_open(queued)?;
        let backend = self.store.credential_backend();
        self.store
            .persistence_tasks
            .spawn_blocking(move || backend.admit_work())
            .await
            .map_err(|e| ExecError::local(500, FailureScope::Request, e.to_string()))?
            .map_err(|e| ExecError::local(500, FailureScope::Request, format!("pending credential recovery: {e}")))?;
        self.ensure_preparation_open(queued)?;
        // Another request may have prepared it while we waited. The registration it is
        // current under is what the refresh commits under.
        let (current, registered) = self.store.get_registered(id).ok_or_else(|| {
            if queued.is_some() {
                stale_refresh_reservation()
            } else {
                ExecError::local(
                    409,
                    FailureScope::Credential,
                    "credential removed or disabled during preparation",
                )
            }
        })?;
        // A background reservation is authority for the exact credential identity its
        // scan reserved, not merely for this ID. Validate it before every shortcut that
        // could otherwise turn a replacement or an already-consumed 401 into a success.
        if let Some(queued) = queued {
            self.validate_queued_refresh(&self.config(), queued, &current, registered)?;
        }
        if current.disabled {
            return Err(ExecError::local(
                409,
                FailureScope::Credential,
                "credential removed or disabled during preparation",
            ));
        }
        // Go `refreshAuthForRequestAtEpoch` under its refresh lock: tokens refused for good
        // are not refreshed again, except by a management refresh.
        if !management && self.store.tokens_refused(&current) {
            return Err(ExecError::local(
                401,
                FailureScope::Credential,
                "credential tokens were refused; sign in again",
            ));
        }
        Ok((guard, (current, registered)))
    }

    fn ensure_preparation_open(&self, queued: Option<QueuedRefresh>) -> Result<(), ExecError> {
        if !self.codex_refreshes.admission_closed.is_cancelled() {
            return Ok(());
        }
        Err(if queued.is_some() {
            stale_refresh_reservation()
        } else {
            ExecError::local(503, FailureScope::Request, "credential preparation is shutting down")
        })
    }

    async fn lock_refresh_document(
        &self,
        cfg: &Arc<Config>,
        current: &Arc<Credential>,
        registered: Registered,
    ) -> Result<Option<LockedCredential>, ExecError> {
        // Every locally owned SQLite document shares the same cross-process lock.
        // Codex above owns its lock in its cancellation-safe transaction instead.
        let Source::File(path) = &current.source else {
            return Ok(None);
        };
        let backend = self.store.credential_backend();
        let lock = self
            .lock_codex_file(path)
            .await
            .map_err(|e| ExecError::local(500, FailureScope::Request, format!("locking credential document: {e}")))?;
        let store = self.store.clone();
        let cfg = cfg.clone();
        let original = current.clone();
        let locked = self
            .store
            .persistence_tasks
            .spawn_blocking(move || {
                store
                    .restore_refresh_document(&backend, &original, registered, &cfg)
                    .map(|fresh| (lock, fresh))
            })
            .await
            .map_err(|e| PatchError::Io(e.to_string()))
            .and_then(|r| r)
            .map_err(|e| {
                ExecError::local(
                    500,
                    FailureScope::Request,
                    format!("reading canonical credential: {e:?}"),
                )
            })?;
        Ok(Some(locked))
    }

    async fn prepare_other(
        &self,
        cfg: &Arc<Config>,
        guard: tokio::sync::OwnedMutexGuard<()>,
        (current, registered): RegisteredCredential,
        PrepareOptions {
            failed,
            management,
            refused,
            queued,
        }: PrepareOptions,
    ) -> Result<RefreshAdmission, ExecError> {
        let document_lock = self.lock_refresh_document(cfg, &current, registered).await?;
        let original_access = ck_provider::credentials::access_token_sha256(&current);
        let (document_lock, (current, registered)) = match document_lock {
            Some((lock, fresh)) => (Some(lock), fresh),
            None => (None, (current, registered)),
        };
        // Recovery/adoption may have replaced the credential while this job waited for
        // its document lock. Re-check both the frozen identity and the reason the job
        // was queued before any grant is spent.
        if let Some(queued) = queued {
            self.ensure_preparation_open(Some(queued))?;
            self.validate_queued_refresh(&self.config(), queued, &current, registered)?;
        }
        if current.disabled {
            return Err(ExecError::local(
                409,
                FailureScope::Credential,
                "credential disabled during preparation",
            ));
        }
        if document_lock.is_some()
            && ((!management
                && failed.is_some()
                && original_access != ck_provider::credentials::access_token_sha256(&current))
                || (failed.is_none() && self.executors.readiness(&current, cfg) == Readiness::Ready))
        {
            return Ok(RefreshAdmission::Committed(current, None));
        }
        let view = current.clone();
        let prepared = match failed {
            Some(_) if management => self.executors.prepare_management(&view, cfg).await,
            Some(_) => self.executors.prepare_forced(&view, cfg).await,
            None => self.executors.prepare(&view, cfg).await,
        };
        let mark_refusal = queued.is_none_or(|queued| queued.trigger != RefreshTrigger::Quota);
        // Still under the preparation lock, so a refresh queued behind this one sees it.
        let patch = prepared.inspect_err(|e| {
            if mark_refusal {
                self.store
                    .note_refresh_failure(refused.as_deref(), &view, registered.registration, e);
            }
        })?;
        let store = self.store.clone();
        let fence = RefreshFence { registered };
        let committed = self
            .store
            .persistence_tasks
            .spawn_blocking({
                let id = current.id.clone();
                move || {
                    let _guard = guard;
                    let _document_lock = document_lock;
                    commit_refresh(&store, &id, &current, fence, &patch, mark_refusal)
                }
            })
            .await
            .map_err(|e| PatchError::Io(e.to_string()))
            .and_then(|r| r)
            .map_err(|e| {
                ExecError::local(
                    500,
                    FailureScope::Request,
                    format!("committing prepared credential: {e:?}"),
                )
            })?;
        Ok(committed)
    }

    /// Runs the executor's single-flighted preparation now, due or not (management
    /// refresh, Go `RefreshAuthFile`). Returns the committed credential, with the hash of the
    /// document stored for it unless there was nothing to store.
    pub async fn refresh_credential(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<(Arc<Credential>, Option<[u8; 32]>), ExecError> {
        let cfg = self.config();
        let revision = self.store.get(id).map(|c| c.revision);
        self.prepare_tracked(id.to_owned(), cfg, revision, true, None)
            .await
            .map(RefreshAdmission::saved)
    }

    /// The current identity and work eligibility of a background reservation. Identity
    /// mismatches and work that no longer belongs to this reservation use one local
    /// refusal, so the job can release its reservation without transferring backoff or
    /// consuming another credential's 401.
    fn validate_queued_refresh(
        &self,
        cfg: &Config,
        queued: QueuedRefresh,
        current: &Arc<Credential>,
        registered: Registered,
    ) -> Result<(), ExecError> {
        validate_queued_identity(&self.store, &current.id, queued, current, registered)?;
        let eligible = match queued.trigger {
            RefreshTrigger::Due | RefreshTrigger::Quota => self.executors.needs_prepare(current, cfg),
            RefreshTrigger::Unauthorized => self.executors.has_refresh_credential(current),
        };
        if !eligible {
            return Err(stale_refresh_reservation());
        }
        Ok(())
    }
}

const STALE_RESERVATION: &str = "credential refresh reservation is stale or no longer eligible";

/// The local refusal of a background job whose reservation no longer names the current
/// enabled credential or the work it was queued for. Status 409 is internal only: no
/// route serves preparation errors directly.
fn stale_refresh_reservation() -> ExecError {
    ExecError::local(409, FailureScope::Credential, STALE_RESERVATION)
}

/// Whether `error` is the internal stale-reservation refusal, not an upstream 409.
pub(crate) fn is_stale_refresh_reservation(error: &ExecError) -> bool {
    !error.upstream && error.status == 409 && error.body.as_ref() == STALE_RESERVATION.as_bytes()
}

/// Whether `current` is still the exact registered identity `queued` reserved.
fn validate_queued_identity(
    store: &Arc<CredentialStore>,
    id: &str,
    queued: QueuedRefresh,
    current: &Arc<Credential>,
    registered: Registered,
) -> Result<(), ExecError> {
    let live = store.get_registered(id);
    if !super::super::proactive_refresh::refresh_candidate(current)
        || current.revision != queued.revision
        || registered != queued.registered
        || store.tokens_rejected(current)
        || (queued.trigger == RefreshTrigger::Unauthorized && !store.pending_unauthorized(id, queued.revision))
        || live.is_none_or(|(live, live_registered)| {
            live.revision != queued.revision || live_registered != queued.registered || live.disabled
        })
    {
        return Err(stale_refresh_reservation());
    }
    Ok(())
}

/// Commits a token refresh of credential `id` that started from `current` under
/// `fence`'s registration: `patch` is what the refresh changed, merged with any edit
/// committed since (Go `UpdateRefreshedAuth`). Blocking.
pub(crate) fn commit_refresh(
    store: &CredentialStore,
    id: &str,
    current: &Credential,
    mut fence: RefreshFence,
    patch: &MetadataPatch,
    recover_unauthorized: bool,
) -> Result<RefreshAdmission, PatchError> {
    let mut revision = current.revision;
    let mut attempt = patch.clone();
    loop {
        match store.apply_refresh(
            id,
            revision,
            fence.clone(),
            &attempt,
            |_| {},
            |c| recover_unauthorized && credentials_changed(current, c),
        ) {
            // Edited since the snapshot (the prepare lock does not hold off other writers),
            // within the refresh's registration: the writer refuses a re-registered ID
            // first (Go "stale registration epoch"), on every retry. Go 935aa6e3: an edit
            // that changed the credentials wins and this refresh is dropped; any other edit
            // is merged with it (Go `MergeRefreshedAuth`), so a rotated refresh token is
            // not lost. Credentials changed and put back since (A→B→A) count as changed:
            // the credential version moved (Go `CredentialVersion`).
            Err(PatchError::Stale { .. }) => {
                // The writer's check, before anything here returns: an ID registered
                // again since then fails as Go's "stale registration epoch" does,
                // whatever its credentials.
                let (latest, now) = store.get_registered(id).ok_or(PatchError::NotFound)?;
                if now.registration != fence.registered.registration {
                    return Err(PatchError::NotFound);
                }
                let (rebased, partition_applies) =
                    rebase_patch(&current.provider, &current.metadata, &latest.metadata, patch);
                // Go 7b0319fb: a Codex token partition the refresh still matches
                // applies even when the other partition changed meanwhile
                // (`CredentialRefreshPatch.CanApplyTo`).
                let moved = now.credential_version != fence.registered.credential_version;
                if (moved || credentials_changed(current, &latest)) && !partition_applies {
                    return Ok(RefreshAdmission::Discarded(latest));
                }
                // Merged into `latest` from here, at its credential version.
                fence.registered = now;
                attempt = rebased;
                revision = latest.revision;
                if attempt.set.is_empty() && attempt.remove.is_empty() {
                    // The edits since replaced all this refresh would write, so it is
                    // discarded while the credential is still `latest`. No rotation is
                    // recorded: none of its tokens were stored, and a mark would delay the
                    // refresh after the next 401. An edit since goes round again: its newer
                    // revision fails the writer's check, as revisions are never reused, so
                    // the empty patch is never written.
                    let at = (revision, fence.registered.credential_version);
                    match store.check_refresh_fence(id, fence.registered.registration, at) {
                        Err(PatchError::Stale { .. }) => continue,
                        checked => return checked.map(RefreshAdmission::Discarded),
                    }
                }
            }
            other => {
                let ((committed, stored), rotated) = other?;
                // Go `updateInternal` after a refresh: new tokens clear the credential's
                // unauthorized cooldowns, keeping live quota blocks (50d5fe18). Here, so a
                // cancelled caller still does.
                if rotated {
                    store.recover_unauthorized(id);
                }
                return Ok(RefreshAdmission::Committed(committed, Some(stored)));
            }
        }
    }
}

/// Go `mergeAuthContent` for a prepare patch computed from `base` (the snapshot) that
/// lost the race to another edit, `user` being the stored metadata now: the part of
/// `patch` to apply on top of `user`. A value the patch did not change keeps the edit;
/// a value both changed keeps the edit unless it is a token payload. A missing key is
/// not JSON null. Codex outer tokens move as one partition (Go `CredentialRefreshPatch`).
/// The Sign in with ChatGPT partition (`siwc`) moves the same way, inside its map. The
/// flag reports whether a refreshed Codex partition still matches the stored version.
// ponytail: no prepare patch sets `proxy_url` or `use_siwc`, so Go's dedicated merges for
// those keys are not ported; add them with the first producer.
fn rebase_patch(
    provider: &str,
    base: &Map<String, Value>,
    user: &Map<String, Value>,
    patch: &MetadataPatch,
) -> (MetadataPatch, bool) {
    // Go `codexOuterCredentialKeys` (internal/auth/codex/token.go).
    const CODEX_OUTER: [&str; 8] = [
        "id_token",
        "access_token",
        "refresh_token",
        "account_id",
        "last_refresh",
        "email",
        "expired",
        "plan_type",
    ];
    // Go `IsAuthTokenPayloadKey`.
    let token_payload = |k: &str| {
        matches!(
            k.trim().to_ascii_lowercase().as_str(),
            "access_token"
                | "refresh_token"
                | "id_token"
                | "session_id"
                | "expired"
                | "last_refresh"
                | "expires_in"
                | "timestamp"
                | "token_type"
                | "user_code"
                | "verification_uri"
                | "verification_uri_complete"
        )
    };
    let codex = provider == "codex";
    let kept_by_user = |k: &str| base.get(k) == user.get(k);
    let mut out = MetadataPatch::default();
    let mut partition_applies = false;
    for (k, v) in &patch.set {
        let outer = codex && (CODEX_OUTER.contains(&k.as_str()) || k == "siwc");
        if !outer && base.get(k) != Some(v) && (kept_by_user(k) || token_payload(k)) {
            out.set.insert(k.clone(), v.clone());
        }
    }
    out.remove = patch
        .remove
        .iter()
        .filter(|k| base.contains_key(*k) && kept_by_user(k))
        .cloned()
        .collect();
    if codex {
        // Go `CredentialRefreshPatch.Apply`: the refreshed tokens apply only while the
        // stored identity is still the one refreshed (or its result), and then only the
        // fields the refresh changed.
        let fields = |m: &Map<String, Value>, keys: &[&str]| -> Map<String, Value> {
            keys.iter()
                .filter_map(|k| m.get(*k).map(|v| ((*k).to_owned(), v.clone())))
                .collect()
        };
        let mut updated = base.clone();
        patch.apply(&mut updated);
        // Go `sameCredentialVersion` (`reflect.DeepEqual` on map reads: null is missing).
        let same = |current: &Map<String, Value>, b: &Map<String, Value>| {
            [
                "access_token",
                "refresh_token",
                "id_token",
                "account_id",
                "client_id",
                "device_id",
            ]
            .iter()
            .all(|k| current.get(*k).filter(|v| !v.is_null()) == b.get(*k).filter(|v| !v.is_null()))
        };
        // The changed fields of one partition, when `current` still holds the version
        // refreshed or its result.
        let changes = |current: &Map<String, Value>, before: &Map<String, Value>, after: &Map<String, Value>| {
            [before, after].into_iter().find(|b| same(current, b)).map(|baseline| {
                after
                    .iter()
                    .filter(|(k, v)| baseline.get(*k) != Some(*v))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Map<String, Value>>()
            })
        };
        let (before, after) = (fields(base, &CODEX_OUTER), fields(&updated, &CODEX_OUTER));
        if before != after
            && let Some(changed) = changes(user, &before, &after)
        {
            partition_applies = true;
            out.set.extend(changed);
        }
        // Go `codexSIWCCredentialKeys`.
        const CODEX_SIWC: [&str; 9] = [
            "access_token",
            "refresh_token",
            "id_token",
            "client_id",
            "device_id",
            "expired",
            "last_refresh",
            "scope",
            "scopes",
        ];
        let siwc = |m: &Map<String, Value>| m.get("siwc").and_then(Value::as_object).cloned().unwrap_or_default();
        let (before, after) = (fields(&siwc(base), &CODEX_SIWC), fields(&siwc(&updated), &CODEX_SIWC));
        let current = siwc(user);
        if before != after
            && let Some(changed) = changes(&current, &before, &after)
        {
            partition_applies = true;
            if !changed.is_empty() {
                let mut merged = current;
                merged.extend(changed);
                out.set.insert("siwc".into(), Value::Object(merged));
            }
        }
    }
    (out, partition_applies)
}
