use super::*;
use crate::observability::capture::{
    dispatcher::Snapshot,
    projection::{Fact, OutboundModel, PhysicalSends, Rejection, SelectedModel},
};
use std::num::NonZeroU32;

#[derive(Clone, Copy)]
pub(super) struct CountRejection {
    attempt: NonZeroU32,
    config: u64,
    epoch: u64,
    slot: u32,
    model: SelectedModel,
    rejection: Rejection,
}

impl CountRejection {
    pub(super) fn at(
        run: &Run<'_>,
        number: u32,
        credential: &Arc<ck_provider::credential::Credential>,
        row: Option<usize>,
        rejection: Rejection,
    ) -> Option<Self> {
        Some(Self {
            attempt: NonZeroU32::new(number)?,
            config: run.rt.observed_config_generation(&run.config)?,
            epoch: run.epoch,
            slot: run.rt.store.observed_slot(run.epoch, credential)?,
            model: match row {
                Some(row) => SelectedModel::Catalogue {
                    ordinal: u32::try_from(row.checked_add(1)?).ok()?,
                },
                None => SelectedModel::Unavailable,
            },
            rejection,
        })
    }
    fn replay(self, run: &Run<'_>, snapshot: Snapshot) -> Option<Exchange> {
        if run.owner_ended()
            || run.rt.observed_config_generation(&run.config)? != self.config
            || !run.rt.store.observed_epoch(self.epoch)
        {
            return None;
        }
        run.rt.observation.get()?.admit_count(
            snapshot,
            self.attempt,
            Fact::GatewayAttempt {
                config_generation: self.config,
                store_generation: self.epoch,
                selected_target: self.slot,
                selected_model: self.model,
                public_model: None,
                physical_sends: PhysicalSends::Unknown,
                outbound_model: OutboundModel::Unavailable,
            },
            self.rejection,
        )
    }
}

/// A qualifying decision travels only in the value the business selector retains or replaces.
#[derive(Clone)]
pub(super) struct Paired<E> {
    pub(super) error: E,
    pub(super) neutral: Option<CountRejection>,
}
impl<E> From<E> for Paired<E> {
    fn from(error: E) -> Self {
        Self { error, neutral: None }
    }
}
impl Paired<ExecError> {
    pub(super) fn failure(self) -> Paired<Failure> {
        Paired {
            error: Failure::Exec(self.error),
            neutral: self.neutral,
        }
    }
}
impl Paired<Failure> {
    pub(super) fn render(self, run: &Run<'_>) -> Response {
        let mut response = run.call.protocol.failure(&self.error);
        if let Some((proof, snapshot)) = self.neutral.zip(run.call.count_snapshot)
            && let Some(exchange) = proof.replay(run, snapshot)
        {
            response.extensions_mut().insert(exchange);
        }
        response
    }
}
