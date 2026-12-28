//! The credential preparation a request waits for: before its first send, and after a 401.

use ck_provider::executors::Readiness;

use super::*;

impl Run<'_> {
    /// A credential that cannot
    /// be sent with yet is prepared first. A failure is the pick's outcome.
    pub(super) async fn prepare(&mut self, mut lease: Lease) -> Result<Lease, ExecError> {
        let credential = lease.credential().clone();
        if self.rt.executors.readiness(&credential, &self.config) != Readiness::PrepareNow {
            return Ok(lease);
        }
        match self.rt.prepare_for_request(&credential, &self.config, false).await {
            Ok(_) => {
                self.adopt(&mut lease);
                Ok(lease)
            }
            Err(error) => {
                let classified = candidate::classify(&error, &credential, &self.rules);
                lease.complete(Selected::Failure(classified));
                Err(error)
            }
        }
    }

    /// Refreshes the credential an upstream refused with a 401.
    /// Whether `lease` now holds its replacement to retry with.
    pub(super) async fn refresh_refused(&mut self, lease: &mut Lease) -> bool {
        self.rt
            .refresh_after_unauthorized(lease.credential(), &self.config)
            .await
            && self.adopt(lease)
    }

    /// Moves `lease` to the revision the store now holds of its credential, if the request
    /// may still use it.
    fn adopt(&mut self, lease: &mut Lease) -> bool {
        let routed = lease.routed.clone();
        let held = lease.credential();
        let next = self
            .current(&routed.route)
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.credential.id == held.id && c.credential.revision != held.revision);
        next.is_some_and(|next| {
            // The selector ignores a result whose pick names another revision.
            lease.picked.revision = next.credential.revision;
            lease.candidate = next;
            true
        })
    }
}
