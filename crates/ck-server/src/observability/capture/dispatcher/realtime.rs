use super::*;
use crate::runtime::config_publication::RoutingSnapshot;
use ck_provider::{codex_live::ModelCarrier, credential::Credential};
use std::num::NonZeroU32;

#[derive(Clone, Copy)]
pub(crate) enum OfferRoute {
    Live,
    RealtimeCalls,
}

pub(crate) enum Invocation {
    Offer {
        route: OfferRoute,
        model_bytes: usize,
        carrier: ModelCarrier,
    },
    PinnedHangup,
}

#[derive(Clone, Copy)]
pub(super) struct AcceptedRealtimeResponse;

pub(crate) struct RealtimeAttempt(Arc<Exchange>, NonZeroU32);
impl RealtimeAttempt {
    pub(crate) fn start(
        rt: &crate::Runtime,
        snapshot: Option<Snapshot>,
        routing: &RoutingSnapshot,
        credential: &Arc<Credential>,
        headers: &axum::http::HeaderMap,
        invocation: Invocation,
    ) -> Option<Self> {
        let snapshot = snapshot?;
        let (route, fact, model, wire) = match invocation {
            // This invocation has exactly one immutable selected spelling, not a catalogue row.
            Invocation::Offer {
                route,
                model_bytes: 1..=65536,
                carrier,
            } => (
                match route {
                    OfferRoute::Live => Route::LiveCall,
                    OfferRoute::RealtimeCalls => Route::RealtimeCall,
                },
                Fact::CallOffer,
                SelectedModel::Uncatalogued { ordinal: 1 },
                match carrier {
                    ModelCarrier::Selected => OutboundModel::Same { ordinal: 1 },
                    ModelCarrier::Absent => OutboundModel::Absent,
                    ModelCarrier::Unavailable => OutboundModel::Unavailable,
                },
            ),
            Invocation::Offer { .. } => return None,
            Invocation::PinnedHangup => (
                Route::RealtimeHangup,
                Fact::PinnedHangup,
                SelectedModel::Unavailable,
                OutboundModel::Unavailable,
            ),
        };
        let config = rt.observed_config_generation(routing.view.config())?;
        let target = u32::try_from(routing.credentials.iter().position(|c| Arc::ptr_eq(c, credential))? + 1).ok()?;
        let exchange = rt.observation.get()?.admit_route(snapshot, route)?;
        let view = View::ClientRequest;
        exchange.record(Record {
            view,
            fact: Fact::Head {
                headers: headers.into(),
                framing: Framing::Unknown,
                length: LengthBucket::Unknown,
                status: None,
            },
        });
        exchange.record(Record { view, fact });
        let n = exchange.gateway_attempt(config, routing.epoch, target, None, model, wire)?;
        Some(Self(exchange, n))
    }

    /// Only a retained answer or an accepted, fully read hangup reaches this response.
    /// Neither is a media-session settlement.
    pub(crate) fn response(
        attempt: Option<Self>,
        rt: &crate::Runtime,
        mut response: axum::response::Response,
    ) -> axum::response::Response {
        if attempt.is_some() {
            response.extensions_mut().insert(AcceptedRealtimeResponse);
        }
        Self::settle(attempt, rt, response, None)
    }

    /// Use the fully read provider answer, not a downstream status or a media error.
    pub(crate) fn call_answer(
        attempt: Option<Self>,
        rt: &crate::Runtime,
        status: u16,
        retained: bool,
        response: axum::response::Response,
    ) -> axum::response::Response {
        if retained {
            return Self::response(attempt, rt, response);
        }
        let Some(failure) = AttemptFailure::provider_rejected(status) else {
            return response;
        };
        Self::settle(attempt, rt, response, Some(failure))
    }

    fn settle(
        attempt: Option<Self>,
        rt: &crate::Runtime,
        mut response: axum::response::Response,
        failure: Option<AttemptFailure>,
    ) -> axum::response::Response {
        let Some(Self(exchange, attempt)) = attempt else {
            return response;
        };
        let revisions = rt.control.quota().revisions();
        exchange.record(Record {
            view: View::UpstreamResponse { attempt },
            fact: Fact::AttemptResult {
                outcome: if failure.is_some() {
                    Outcome::Failed
                } else {
                    Outcome::Completed
                },
                failure,
                reported_total: None,
                charged: None,
                live_revision: revisions.live,
                saved_revision: revisions.saved,
            },
        });
        exchange.completed.fetch_add(1, Ordering::Release);
        response.extensions_mut().insert(exchange);
        response
    }
}
impl Exchange {
    pub(crate) fn recognizes_final_http_frame(&self) -> bool {
        matches!(
            self.route,
            Route::LiveCall | Route::RealtimeCall | Route::RealtimeHangup | Route::CountTokens
        )
    }
}
