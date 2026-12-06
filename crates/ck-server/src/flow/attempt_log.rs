use ck_data_control::select::Pick;
use ck_provider::candidate::ProviderCandidate;

use super::Run;
use crate::log;

pub(super) fn line(run: &Run<'_>, number: u32, pick: Pick, candidate: &ProviderCandidate, upstream: &str) -> log::Line {
    log::Line {
        request: run.request.id(),
        reference: run.call.reference.clone(),
        route: run.call.model.clone(),
        attempt: number,
        selection: pick_name(pick),
        target: format!("{}/{upstream}", entry_name(candidate)),
        began: run.call.began,
    }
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
