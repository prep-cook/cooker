use ck_data_control::select::Pick;
use ck_provider::candidate::ProviderCandidate;
use ck_provider::exec::ExecError;
use ck_quota::upstream::canonical_model;

use super::{Run, Target};
use crate::log;
use crate::observability::{api::Clock, error_log::Attempt};

pub(super) fn line(run: &Run<'_>, number: u32, pick: Pick, candidate: &ProviderCandidate, upstream: &str) -> log::Line {
    log::Line {
        request: run.call.origin.request_id().to_owned(),
        reference: run.call.reference.clone(),
        route: run.call.model.clone(),
        attempt: number,
        selection: pick_name(pick),
        target: format!("{}/{upstream}", entry_name(candidate)),
        began: run.call.began,
    }
}

/// Notes the settled attempt for the failed-request file. `answered` is the status of the
/// response a producer read; without one, `status` is the upstream's if the error is.
pub(super) fn note(clock: &Clock, target: &Target, answered: Option<u16>, status: u16, error: Option<&ExecError>) {
    clock.attempted(Attempt {
        provider: target.candidate.credential.provider.clone(),
        credential: entry_name(&target.candidate).to_owned(),
        // The client writes the `(thinking)` suffix.
        model: canonical_model(&target.upstream_model).to_owned(),
        upstream_status: answered.or_else(|| error.is_none_or(|e| e.upstream).then_some(status)),
        error_class: error.map(|e| format!("{:?}", e.scope)),
    });
}

/// The baseline `Providers::name`: configured entry, or `type/file` for a login.
pub(super) fn entry_name(candidate: &ProviderCandidate) -> &str {
    let index = usize::from(!matches!(
        candidate.credential.source,
        ck_provider::credential::Source::Config { .. }
    ));
    candidate
        .selector_names
        .get(index)
        .map_or(&candidate.credential.provider, String::as_str)
}

pub(super) fn pick_name(pick: Pick) -> &'static str {
    match pick {
        Pick::Sticky => "sticky",
        Pick::Fresh => "fresh",
        Pick::Rebind => "rebind",
    }
}
