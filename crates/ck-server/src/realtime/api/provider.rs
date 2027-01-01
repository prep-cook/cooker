//! The requested name selects the account. Pricing and the upstream use the unprefixed name.

use std::sync::Arc;

use axum::http::{HeaderMap, Uri};
use ck_data_control::select::RouteMatch;
use ck_provider::candidate::ProviderCandidate;
use ck_provider::codex_live::{self, DialError, LiveSocket, LiveTarget};
use ck_provider::credential::Credential;
use ck_provider::gostr::GoStr;
use ck_provider::registry::dynamic::{auth_kind, canonical_model, credential_prefix, excluded, strip_prefix};
use ck_provider::xai;

use crate::runtime::{config_publication::RoutingSnapshot, state::Runtime};

fn voice(requested: &str) -> Option<&str> {
    let model = requested.split_once('/').map_or(requested, |(_, model)| model);
    model.go_lower().starts_with("grok-voice").then_some(model)
}

pub(super) fn voice_call(model: &str, uri: &Uri) -> bool {
    voice(model).is_some()
        || crate::net::access::query_get(uri.query().unwrap_or_default(), "model")
            .is_some_and(|value| voice(String::from_utf8_lossy(&value).trim()).is_some())
}

#[derive(PartialEq)]
pub(super) enum LiveModel<'a> {
    // A sideband is pinned to its call and needs no price check.
    Codex(Option<String>),
    Grok { requested: &'a str, upstream: &'a str },
}

impl<'a> LiveModel<'a> {
    pub fn direct(requested: &'a str) -> Self {
        match voice(requested) {
            Some(upstream) => Self::Grok { requested, upstream },
            None => Self::Codex(Some(codex_live::codex_model(requested))),
        }
    }

    pub fn upstream(&self) -> Option<&str> {
        match self {
            Self::Codex(model) => model.as_deref(),
            Self::Grok { upstream, .. } => Some(upstream),
        }
    }

    pub async fn dial(
        &self,
        rt: &Runtime,
        target: &LiveTarget<'_>,
        requested: &str,
        headers: &HeaderMap,
    ) -> Result<LiveSocket, DialError> {
        let protocols = super::socket::subprotocols(headers);
        let offered = |name: &str| protocols.iter().any(|p| p == name);
        match self {
            Self::Grok { upstream, .. } => {
                rt.executors
                    .openai
                    .xai
                    .voice_websocket(target.credential, target.cfg, upstream, offered("realtime"))
                    .await
            }
            Self::Codex(_) => {
                let codex = &rt.executors.codex;
                let url = codex_live::direct_url(&codex.live_endpoints().api_base, requested);
                codex
                    .live_websocket(target, &url, codex_live::direct_headers(headers), protocols)
                    .await
            }
        }
    }

    pub fn provider(&self) -> &'static str {
        match self {
            Self::Codex(_) => "codex",
            Self::Grok { .. } => xai::PROVIDER,
        }
    }

    pub fn route(&self) -> RouteMatch {
        RouteMatch {
            providers: vec![self.provider().into()],
            model: match self {
                Self::Codex(_) => String::new(),
                Self::Grok { requested, .. } => (*requested).into(),
            },
            ..RouteMatch::default()
        }
    }

    pub fn candidate(
        &self,
        rt: &Runtime,
        snapshot: &RoutingSnapshot,
        credential: &Arc<Credential>,
    ) -> Option<ProviderCandidate> {
        if credential.provider != self.provider() {
            return None;
        }
        let (route, model) = match *self {
            Self::Codex(_) if auth_kind(credential) == Some("oauth") => ("", String::new()),
            Self::Codex(_) => return None,
            Self::Grok { requested, upstream } => {
                let cfg = snapshot.view.config();
                let prefix = credential_prefix(credential);
                let forced = cfg.routing.force_model_prefix && !prefix.is_empty() && prefix != upstream;
                let model = canonical_model(upstream);
                if strip_prefix(requested, credential) != upstream
                    || (forced && requested == upstream)
                    || !xai::supports_voice(credential)
                    || excluded(cfg, credential, model)
                {
                    return None;
                }
                (requested, model.go_lower())
            }
        };
        Some(ProviderCandidate::new(
            credential.clone(),
            &snapshot.rules,
            route,
            model,
            rt.executors.windows(credential),
        ))
    }
}
