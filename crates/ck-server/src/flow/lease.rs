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

pub(super) struct LeaseResult {
    pub(super) outcome: Selected,
    #[cfg_attr(not(test), expect(dead_code, reason = "No production reader in this slice"))]
    pub(super) chat_rejection: Option<ChatRejection>,
    #[cfg_attr(not(test), expect(dead_code, reason = "No production reader in this slice"))]
    pub(super) native_terminal: Option<NativeTerminal>,
}

impl From<Selected> for LeaseResult {
    fn from(outcome: Selected) -> Self {
        Self {
            outcome,
            chat_rejection: None,
            native_terminal: None,
        }
    }
}

/// One pick's selection result (old `runtime::state::Lease`, 546ca49d runtime/state.rs:
/// 1624-1683). An unsent lease releases only its probe reservation. Results for sent
/// attempts go back through the selector under the execution-state key.
pub(crate) struct Lease {
    control: Arc<DataControl>,
    /// The credential store, which records the result's store half (old `record_model`).
    store: Arc<crate::runtime::credential_store::CredentialStore>,
    pub(super) routed: Arc<Routed>,
    pub(super) candidate: Arc<ProviderCandidate>,
    pub(super) picked: Picked,
    /// The model key the outcome is recorded under (Go `stateModelForExecution`).
    pub(super) execution_model: String,
    pub(super) reported: bool,
    pub(super) bind_on_dispatch: bool,
    pub(super) started: bool,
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
    /// lease (old `Lease::note`).
    pub(super) fn note(&self, model: &str, result: &LeaseResult) {
        let outcome = &result.outcome;
        #[cfg(test)]
        {
            super::tests::observe_result(self.reported, outcome, result.chat_rejection.as_ref());
            super::tests::native_terminal::observe(
                self.reported,
                outcome,
                result
                    .native_terminal
                    .as_ref()
                    .map(|fact| (fact.correlation.as_str(), fact.ordinal, fact.failure)),
            );
        }
        let picked = Picked {
            model: model.to_owned(),
            ..self.picked.clone()
        };
        self.store.record_result(&self.candidate.credential, outcome, || {
            self.control.selector().record(
                self.routed.selection(&[]),
                &picked,
                &*self.candidate,
                outcome,
                Instant::now(),
            );
        });
    }

    pub(super) fn complete(mut self, result: impl Into<LeaseResult>) {
        self.report(result.into());
    }

    fn report(&mut self, result: LeaseResult) {
        if std::mem::replace(&mut self.reported, true) {
            return;
        }
        let model = self.execution_model.clone();
        self.note(&model, &result);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.started {
            self.report(Selected::Cancelled.into());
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
