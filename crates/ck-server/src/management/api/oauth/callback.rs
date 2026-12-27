//! The provider's answer: the listener's callback hook and what the API's callbacks accept.

use ck_config::gostr::GoStr;
use std::sync::Arc;

use super::auth_files::Query;
use super::{Delivery, Management, valid_state};
use crate::store::held_login::oauth_provider_key;

/// Installs the main listener's provider-callback hook (Go's `/anthropic/callback`
/// etc. call `WriteOAuthCallbackFileForPendingSession`).
pub(in super::super) fn install_callback_sink(state: &Arc<Management>) {
    let weak = Arc::downgrade(state);
    state
        .rt
        .set_oauth_callback_sink(Some(Arc::new(move |cb: &crate::runtime::state::OAuthCallback| {
            weak.upgrade().map_or(Delivery::NotPending, |m| {
                m.oauth.deliver(cb.provider, &cb.state, &cb.code, &cb.error)
            })
        })));
}

/// What a provider sent back with the browser.
#[derive(Default)]
pub(in super::super) struct CallbackRequest {
    pub(in super::super) provider: String,
    pub(in super::super) redirect_url: String,
    pub(in super::super) code: String,
    pub(in super::super) state: String,
    pub(in super::super) error: String,
    /// The client ID a Sign in with ChatGPT authorization issued.
    pub(in super::super) client_id: String,
}

/// Why a callback was not accepted.
#[derive(Debug, PartialEq, Eq)]
pub(in super::super) enum Refused {
    /// It cannot be read, or does not fit the sign-in; the sign-in goes on waiting.
    Invalid(&'static str),
    /// No sign-in has its state, or it is put together from two answers.
    Unknown,
    /// Its sign-in has ended or has its answer already.
    Ended(String),
}

/// Go `handleOAuthCallback` and, for a Sign in with ChatGPT binding,
/// `handleOAuthCallbackV8`: hands the provider's answer to the pending sign-in its state
/// names. `query` is a GET's query.
pub(in super::super) fn accept(
    state: &Arc<Management>,
    req: &CallbackRequest,
    query: Option<&Query>,
) -> Result<(), Refused> {
    super::siwc::callback(state, req, query).unwrap_or_else(|| accept_login(state, req))
}

/// Takes `sent`, a parameter of `redirect_url`, for the field `given` where that is empty.
/// Whether the two agree: where they differ, the callback mixes the answers of two sign-ins.
pub(in super::super) fn agree(given: &mut String, sent: &str) -> bool {
    let sent = sent.trim();
    if given.is_empty() {
        *given = sent.to_owned();
    }
    sent.is_empty() || *given == sent
}

/// The address `redirect_url` that the browser ended on, for the sign-in `id` alone.
pub(in super::super) fn accept_pasted(state: &Arc<Management>, id: &str, redirect_url: String) -> Result<(), Refused> {
    let secret = state.oauth.state_of(id).ok_or(Refused::Unknown)?;
    let query = redirect_query(redirect_url.trim()).ok_or(Refused::Invalid("invalid redirect_url"))?;
    let query = Query::parse(Some(query));
    match query.first("state").trim() {
        "" => return Err(Refused::Invalid("the address has no state")),
        sent if sent != secret => return Err(Refused::Unknown),
        _ => {}
    }
    let req = CallbackRequest {
        redirect_url,
        ..CallbackRequest::default()
    };
    accept(state, &req, None)
}

fn accept_login(state: &Management, req: &CallbackRequest) -> Result<(), Refused> {
    let (mut sid, mut code, mut error) = (
        req.state.trim().to_owned(),
        req.code.trim().to_owned(),
        req.error.trim().to_owned(),
    );
    let redirect = req.redirect_url.trim();
    if !redirect.is_empty() {
        let q = Query::parse(Some(
            redirect_query(redirect).ok_or(Refused::Invalid("invalid redirect_url"))?,
        ));
        let denied = match q.first("error").trim() {
            "" => q.first("error_description"),
            denied => denied,
        };
        if !(agree(&mut sid, q.first("state")) && agree(&mut code, q.first("code")) && agree(&mut error, denied)) {
            return Err(Refused::Unknown);
        }
    }
    if sid.is_empty() {
        return Err(Refused::Invalid("state is required"));
    }
    if !valid_state(&sid) {
        return Err(Refused::Invalid("invalid state"));
    }
    if code.is_empty() && error.is_empty() {
        return Err(Refused::Invalid("code or error is required"));
    }
    let (session_provider, status, completed) = state.oauth.details(&sid).ok_or(Refused::Unknown)?;
    if completed {
        return Err(Refused::Ended("the sign-in is already completed".into()));
    }
    if !status.is_empty() {
        return Err(Refused::Ended(status));
    }
    let answered = || Refused::Ended("the sign-in already has its callback".into());
    if !state.oauth.waits(&sid) {
        return Err(answered());
    }
    let provider = match req.provider.trim() {
        "" => session_provider.clone(),
        p => p.to_owned(),
    };
    let Some(canonical) = oauth_provider_key(&provider) else {
        return Err(Refused::Invalid("unsupported provider"));
    };
    if !session_provider.go_eq_fold(&canonical) {
        return Err(Refused::Invalid("provider does not match state"));
    }
    match state.oauth.deliver(&canonical, &sid, &code, &error) {
        Delivery::Delivered => Ok(()),
        Delivery::Answered => Err(answered()),
        Delivery::NotPending | Delivery::RequiresV8 => match state.oauth.get(&sid) {
            Some((_, status, false)) if !status.is_empty() => Err(Refused::Ended(status)),
            _ => Err(Refused::Ended("the sign-in is not pending".into())),
        },
    }
}

/// `url.Parse(raw).RawQuery`, or `None` where Go's parser fails.
fn redirect_query(raw: &str) -> Option<String> {
    ck_config::go_url::parse(raw)?;
    let without_fragment = raw.split('#').next().unwrap_or_default();
    Some(
        without_fragment
            .split_once('?')
            .map(|(_, q)| q.to_owned())
            .unwrap_or_default(),
    )
}
