//! Credential preparation that a client request waits for.

use super::*;

impl Runtime {
    /// Prepares `credential` in a task of its own: a client that leaves cannot drop a
    /// grant whose rotated tokens are not stored yet. `refused` marks a credential whose
    /// token an upstream answered with a 401, which is refreshed whether due or not.
    pub(crate) async fn prepare_for_request(
        self: &Arc<Self>,
        credential: &Arc<Credential>,
        cfg: &Arc<Config>,
        refused: bool,
    ) -> Result<Arc<Credential>, ExecError> {
        let failed = refused.then_some(credential.revision);
        let refused = refused.then(|| credential.clone());
        self.prepare_tracked(credential.id.clone(), cfg.clone(), failed, false, refused)
            .await
            .map(RefreshAdmission::credential)
    }

    /// Keep the grant and its commit alive if the caller disconnects between them.
    pub(super) async fn prepare_tracked(
        self: &Arc<Self>,
        id: String,
        cfg: Arc<Config>,
        failed: Option<u64>,
        management: bool,
        refused: Option<Arc<Credential>>,
    ) -> Result<RefreshAdmission, ExecError> {
        let rt = self.clone();
        self.codex_refreshes
            .tasks
            .spawn(async move {
                rt.prepare_credential_with(&id, &cfg, failed, management, refused.as_deref(), None)
                    .await
            })
            .await
            .map_err(|_| ExecError::local(500, FailureScope::Request, "credential preparation failed"))?
    }

    /// Go `tryRefreshAfterUnauthorized`: after an upstream 401 on a credential whose
    /// executor reports a refresh credential, prepare it once (due or not). Whether the
    /// store now holds a replacement to retry with.
    pub(crate) async fn refresh_after_unauthorized(
        self: &Arc<Self>,
        credential: &Arc<Credential>,
        cfg: &Arc<Config>,
    ) -> bool {
        if !self.executors.has_refresh_credential(credential) {
            return false;
        }
        match self.prepare_for_request(credential, cfg, true).await {
            Ok(current) => current.revision != credential.revision,
            Err(error) => {
                tracing::warn!(status = error.status, "credential refresh after an upstream 401 failed");
                false
            }
        }
    }
}
