//! What a client key is held to on these routes: its places, and the models its sessions run.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::Request;
use axum::http::{Method, header};
use axum::response::Response;
use ck_data_control::select::{RouteMatch, Selection, SessionKeys};
use ck_data_control::{Full, KeyRecord, Refused, RequestContext, allowed};
use ck_provider::candidate::ProviderCandidate;
use ck_provider::codex_live::{DEFAULT_MODEL, DEFAULT_STANDARD_MODEL, codex_model};
use ck_provider::credential::Credential;
use ck_provider::json;
use ck_provider::registry::dynamic::auth_kind;

use super::{Principal, realtime_error};
use crate::net::access;
use crate::runtime::{config_publication::RoutingSnapshot, state::Runtime};

// Live routes select by sign-in kind, not by model.
pub(super) fn oauth_route() -> RouteMatch {
    RouteMatch {
        providers: vec!["codex".into()],
        ..RouteMatch::default()
    }
}

pub(super) fn oauth_candidate(
    rt: &Runtime,
    snapshot: &RoutingSnapshot,
    credential: &Arc<Credential>,
) -> Option<ProviderCandidate> {
    (credential.provider == "codex" && auth_kind(credential) == Some("oauth")).then(|| {
        ProviderCandidate::new(
            credential.clone(),
            &snapshot.rules,
            "",
            String::new(),
            rt.executors.windows(credential),
        )
    })
}

/// Whether the live selector can choose this credential for a key, without taking a lease.
pub(crate) fn can_select_live(
    rt: &Runtime,
    snapshot: &RoutingSnapshot,
    credential: &Arc<Credential>,
    key: &ck_config::ClientKey,
) -> bool {
    let models = key.models.as_deref();
    let live = allowed(models, DEFAULT_STANDARD_MODEL)
        || allowed(models, DEFAULT_MODEL)
        || models.is_some_and(|names| names.iter().any(|name| codex_model(name) == DEFAULT_MODEL));
    if !live || key.cost_limited() && !rt.costs.priced(snapshot.view.config(), credential, DEFAULT_MODEL) {
        return false;
    }
    let Some(candidate) = oauth_candidate(rt, snapshot, credential) else {
        return false;
    };
    let selection = Selection {
        routing: &snapshot.view.config().routing,
        route: &oauth_route(),
        session: &SessionKeys::default(),
        lcp: None,
        exclude: &[],
    };
    let selector = rt.control.selector();
    selector.can_pick(selection, &[&candidate], Instant::now()).is_ok()
}

/// Whether `req` opens a session, which holds a place of its key until it ends: a call's offer,
/// or a socket that joins no call. Joining, ending and preparing one take no place.
fn opens_session(req: &Request) -> bool {
    let path = req.uri().path();
    match *req.method() {
        Method::POST => matches!(path, "/v1/live" | "/v1/realtime" | "/v1/realtime/calls"),
        Method::GET => {
            let call = access::query_get(req.uri().query().unwrap_or_default(), "call_id");
            path == "/v1/realtime" && call.is_none_or(|id| String::from_utf8_lossy(&id).trim().is_empty())
        }
        _ => false,
    }
}

/// Early admission of `req` for the client key `record`.
pub(super) fn admit_record(
    rt: &Runtime,
    record: KeyRecord<'_>,
    req: &Request,
) -> Result<Arc<RequestContext>, Box<Response>> {
    let admitted = if req.method() == Method::POST && req.uri().path().ends_with("/hangup") {
        // Authentication already resolved the key. Hangup checks ownership and starts no work.
        rt.control.private_exchange().map_err(Refused::Busy)
    } else if opens_session(req) {
        rt.control.admit(record)
    } else {
        rt.control.admit_uncounted(record)
    };
    admitted.map(Arc::new).map_err(|refused| {
        Box::new(match refused {
            Refused::Busy(_) => crate::inference::errors::BUSY.openai(),
            Refused::Quota { reason, .. } => crate::inference::errors::Refusal::quota(reason).openai(),
            Refused::Full(full) => no_place(full),
        })
    })
}

fn no_place(full: Full) -> Response {
    let (message, seconds) = access::full(full);
    let mut response = realtime_error(429, message, "rate_limit_exceeded");
    if let Some(seconds) = seconds {
        response.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    }
    response
}

impl Principal {
    /// The patterns of the models the client key may ask for; `None` when it may ask for any.
    pub(super) fn models(&self) -> Option<&[String]> {
        let mut keys = self.routing.view.config().client_keys.iter();
        keys.find(|key| key.id == self.key)?.models.as_deref()
    }

    /// The refusal of a session with `model`, if the key may not use it.
    pub(super) fn refuse_model(&self, model: &str) -> Option<Response> {
        if allowed(self.models(), model) {
            return None;
        }
        self.request.withdraw();
        let message = access::model_refusal(model);
        Some(realtime_error(403, &message, "model_not_allowed"))
    }
}

/// Why a client event may not be forwarded: it changes the session to a model that a key held to
/// `models` may not use.
pub(super) fn refused_update(models: Option<&[String]>, event: &[u8]) -> Option<String> {
    models?;
    let model = json::get(event, "session.model");
    if model.kind != json::Kind::String || allowed(models, &model.str()) {
        return None;
    }
    Some(access::model_refusal(&model.str()))
}
