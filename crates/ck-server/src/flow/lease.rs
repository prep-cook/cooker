use super::*;
use ck_data_control::select::{Selection, Selector};

pub(super) fn pick_candidate(
    selector: &Selector,
    selection: Selection<'_>,
    candidates: &[Arc<ProviderCandidate>],
    eager_affinity: bool,
) -> Result<Picked, AcquireError> {
    let now = Instant::now();
    let candidates = refs(candidates);
    if eager_affinity {
        selector.pick(selection, &candidates, now)
    } else {
        selector.pick_for_dispatch(selection, &candidates, now)
    }
}

/// One pick's selection result. An unsent lease releases only its probe reservation. Results for sent
/// attempts go back through the selector under the execution-state key.
pub(crate) struct Lease {
    control: Arc<DataControl>,
    /// The credential store, which records the result's store half.
    store: Arc<crate::runtime::credential_store::CredentialStore>,
    pub(super) routed: Arc<Routed>,
    pub(super) candidate: Arc<ProviderCandidate>,
    pub(super) picked: Picked,
    /// The model key the outcome is recorded under (`registry::state_model`).
    pub(super) execution_model: String,
    pub(super) reported: bool,
    pub(super) bind_on_dispatch: bool,
    pub(super) started: bool,
    pub(super) job_submitted: bool,
    pub(super) account_test: bool,
}

impl Lease {
    pub(super) fn new(
        control: Arc<DataControl>,
        store: Arc<crate::runtime::credential_store::CredentialStore>,
        routed: Arc<Routed>,
        candidate: Arc<ProviderCandidate>,
        picked: Picked,
        bind_on_dispatch: bool,
    ) -> Self {
        Lease {
            execution_model: picked.model.clone(),
            control,
            store,
            routed,
            candidate,
            picked,
            reported: false,
            bind_on_dispatch,
            started: false,
            job_submitted: false,
            account_test: false,
        }
    }

    /// A lease held for a live session. The selection itself is the live dispatch's
    /// hold, so its close keeps the realtime lane's cancellation result rather than the
    /// document dispatcher's unsent-lease path.
    pub(crate) fn live_hold(
        control: Arc<DataControl>,
        store: Arc<crate::runtime::credential_store::CredentialStore>,
        routed: Arc<Routed>,
        candidate: Arc<ProviderCandidate>,
        picked: Picked,
    ) -> Self {
        let mut lease = Self::new(control, store, routed, candidate, picked, false);
        lease.started = true;
        lease
    }

    pub(crate) fn credential(&self) -> &Arc<ck_provider::credential::Credential> {
        &self.candidate.credential
    }

    pub(crate) fn selection_description(&self) -> (&'static str, String) {
        (pick_name(self.picked.pick), entry_name(&self.candidate).to_owned())
    }

    /// The pick under the execution-state key.
    pub(super) fn stamped(&self) -> Picked {
        Picked {
            model: self.execution_model.clone(),
            ..self.picked.clone()
        }
    }

    /// A new upstream dispatch on this lease.
    pub(super) fn redispatch(&mut self) {
        self.control.selector().redispatch(&mut self.picked);
    }

    pub(super) fn begin_attempt(&mut self) -> Arc<ProviderCandidate> {
        self.started = false;
        self.job_submitted = false;
        // A refresh replaces the candidate, so mark each send rather than the initial pick.
        if self.account_test && ck_provider::antigravity::handles(&self.credential().provider) {
            let test = ck_provider::antigravity::for_account_test(self.credential());
            Arc::make_mut(&mut self.candidate).credential = Arc::new(test);
        }
        self.candidate.clone()
    }

    pub(super) fn mark_started(&mut self, selected_sent: &mut bool) {
        self.started = true;
        *selected_sent = true;
    }

    /// The upstream accepted this attempt (its first deliverable response).
    pub(super) fn accepted(&self) {
        self.control
            .selector()
            .accepted(&self.stamped(), &*self.candidate, Instant::now());
    }

    /// Records an intermediate outcome for one model of an alias pool without ending the
    /// lease.
    pub(super) fn note(&self, model: &str, outcome: &Selected) {
        #[cfg(test)]
        super::tests::observe_result(self.reported, outcome);
        let picked = Picked {
            model: model.to_owned(),
            ..self.picked.clone()
        };
        let records = self.store.record_result(&self.candidate.credential, outcome, || {
            self.control.selector().record(
                self.routed.selection(&[]),
                &picked,
                &*self.candidate,
                outcome,
                Instant::now(),
            );
        });
        // The event carries the credential's state after this result.
        if let (Some(records), Some(queue), Selected::Failure(failure) | Selected::Neutral(failure)) =
            (records, self.store.error_events.get(), outcome)
        {
            queue.enqueue_error(&crate::observability::error_events::payload(
                &self.candidate.credential,
                model,
                failure,
                &records,
            ));
        }
    }

    pub(super) fn complete(mut self, outcome: Selected) {
        self.report(&outcome);
    }

    fn report(&mut self, outcome: &Selected) {
        if std::mem::replace(&mut self.reported, true) {
            return;
        }
        let model = self.execution_model.clone();
        self.note(&model, outcome);
    }
}

/// A lease left to its attempt's finalizer, and whether that reports any outcome. If not, the
/// turn was dropped with its client, and only a failure of the producer is still a result.
pub(super) type Handed = (Lease, bool);

/// A lease in the hands of the turn while its attempt runs. Dropped with a turn whose client
/// left, it goes to the attempt's finalizer.
pub(super) struct Held {
    lease: Option<Lease>,
    finalizer: Option<oneshot::Sender<Handed>>,
    /// Whether the finalizer reports any outcome: it reads on for the usage, or the attempt
    /// committed.
    any_outcome: bool,
}

impl Held {
    pub(super) fn new(lease: Lease, finalizer: oneshot::Sender<Handed>, drains: bool) -> Self {
        Self {
            lease: Some(lease),
            finalizer: Some(finalizer),
            any_outcome: drains,
        }
    }

    pub(super) fn take(mut self) -> Lease {
        self.lease.take().expect("a held lease")
    }

    /// Leaves the lease to the finalizer.
    pub(super) fn hand_over(mut self) {
        self.any_outcome = true;
    }
}

impl std::ops::Deref for Held {
    type Target = Lease;

    fn deref(&self) -> &Lease {
        self.lease.as_ref().expect("a held lease")
    }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Lease {
        self.lease.as_mut().expect("a held lease")
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let (Some(lease), Some(finalizer)) = (self.lease.take(), self.finalizer.take()) {
            let _ = finalizer.send((lease, self.any_outcome));
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A cancelled account test has no probe of its own to release.
        if self.account_test && !self.reported {
            self.picked.generation = self.control.selector().upstream().outside_selection_generation();
        }
        if self.started {
            self.report(&Selected::Cancelled);
        } else if !self.reported {
            // Free the original selection's probe without recording a credential attempt.
            self.control.selector().record(
                self.routed.selection(&[]),
                &self.picked,
                &*self.candidate,
                &Selected::Cancelled,
                Instant::now(),
            );
        }
    }
}
