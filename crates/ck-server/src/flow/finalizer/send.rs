//! The dispatch of an attempt: one upstream exchange, until it answers or its owner ends it.

use std::sync::{Mutex, PoisonError};

use ck_data_control::continuation::Confirmation;
use ck_provider::exec::UsageSink;
use ck_provider::executors::TurnCancel;
use ck_provider::pipeline::Started;

use super::*;
use crate::observability::capture::projection::SelectedModel;

/// What the upstream exchange takes over. Dropped whole when nothing is sent, in this order:
/// the document's quota is free before a reader waits on a stream lock.
pub(in crate::flow) struct Wire {
    pub(in crate::flow) fenced: codec::Fenced,
    pub(in crate::flow) readers: ResponseReaders,
    pub(in crate::flow) response: Writer,
    /// An allocation handle of the request stream, for this attempt's request egress.
    pub(in crate::flow) upload: Writer,
}

impl Finalizer {
    /// Sends the request and waits for the upstream's answer, unless a shutdown or the client
    /// ends the attempt first.
    pub(super) async fn send<'a>(
        &'a self,
        target: &Target,
        wire: Wire,
        session: Option<&str>,
        streams: &Streams,
        seen: &mut Progress<'a>,
    ) -> Result<(Started, Option<TurnCancel>), ExecError> {
        // Declared first: the upload outlives the request encoded with it.
        let Wire {
            mut upload,
            response,
            readers,
            fenced,
        } = wire;
        let (rt, call) = (&self.rt, &self.call);
        let provider = Attempt {
            credential: &target.candidate.credential,
            cfg: &self.config,
            model: &target.upstream_model,
            headers: &call.headers,
            resolved_model: target.capability.as_ref(),
            identity: self.identity,
        };
        let live = || !self.owner_ended() && call.protocol.can_dispatch(rt, call, &target.candidate.credential);
        let storage = |wire_target, confirm: bool| self.may_store(&seen.confirmation, wire_target, confirm);
        let lookup = |key| {
            self.previous
                .and_then(|id| rt.responses.native_binding(&call.scope, id, key))
        };
        let mut request = Request::owned(fenced, self.client(session, &seen.usage))
            .with_gemini_wire(self.gemini_wire)
            .with_reply_limit(self.private.then_some(router::REPLY_LIMIT))
            .with_resend_fence(&live)
            .with_native(self.native.as_ref(), self.previous.map(|_| &lookup as &_), &storage);
        let mut observe = None;
        let start = async {
            observe = self.observe_dispatch(target);
            if call.socket.is_some() && !self.http_only {
                rt.executors
                    .start_turn(&provider, &mut request, &mut upload, response, readers)
                    .await
            } else {
                rt.executors
                    .start(&provider, &mut request, &mut upload, response, readers)
                    .await
                    .map(|started| (started, None))
            }
        };
        let answer = tokio::select! {
            biased;
            _ = rt.response_shutdown.cancelled() => {
                streams.response.allocator().finish(Terminal::Shutdown);
                Err(ended(Terminal::Shutdown))
            }
            _ = self.client_left(&seen.usage, &mut seen.drain_until) => {
                streams.response.allocator().finish(Terminal::Cancelled);
                Err(ended(Terminal::Cancelled))
            }
            result = start => result,
        };
        // An HTTP client that left ended its attempt, whatever upstream refused since.
        let departed =
            self.drains && call.socket.is_none() && self.cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
        let answer = answer.map_err(|error| if departed { ended(Terminal::Cancelled) } else { error });
        if !answer.as_ref().is_err_and(|error| seen.unsent_storage(error).is_some()) {
            seen.logical = observe.and_then(|record| record());
        }
        if !self.private && !self.account_test && answer.as_ref().err().is_none_or(|error| error.upstream) {
            rt.observe_quota(&target.candidate.credential);
        }
        answer
    }

    /// An LCP pick's session is the attempt's canonical session.
    pub(super) fn client_session(&self, picked: &Picked) -> Option<String> {
        match &picked.lcp {
            Some(m) => Some(session::bound_session_identity(&m.session)),
            None => self.routed.session.session.clone(),
        }
    }

    /// The client facts of the exchange. The observer adds telemetry only: usage comes from the
    /// canonical stream.
    fn client<'c>(&'c self, session: Option<&'c str>, usage: &'c UsageSink) -> Client<'c> {
        let call = &self.call;
        Client {
            caller: &call.access,
            headers: &call.headers,
            route: call.path(),
            alt: call.alt.as_deref(),
            streaming: (call.protocol != Protocol::Chat).then_some(call.stream),
            session,
            execution_session: call
                .socket
                .as_ref()
                .filter(|_| !self.http_only)
                .map(|socket| socket.execution.id.as_str()),
            derived_session: self.derived_session.as_deref(),
            usage,
            original: &call.body,
        }
    }

    /// Whether the exchange may store at `wire_target`; to confirm it, whether it holds the claim.
    fn may_store<'a>(
        &'a self,
        confirmation: &Mutex<Option<Confirmation<'a>>>,
        wire_target: [u8; 32],
        confirm: bool,
    ) -> bool {
        if !confirm {
            return self.rt.continuation.may_store(wire_target);
        }
        let mut held = confirmation.lock().unwrap_or_else(PoisonError::into_inner);
        debug_assert!(held.is_none());
        *held = self.rt.continuation.confirm(wire_target);
        held.is_some()
    }

    /// Takes the observation's configuration at dispatch, but records only counted attempts.
    fn observe_dispatch<'a>(
        &'a self,
        target: &'a Target,
    ) -> Option<impl FnOnce() -> Option<std::num::NonZeroU32> + 'a> {
        let obs = self.call.observation.as_ref()?;
        let config = self.rt.observed_config_generation(&self.config);
        Some(move || {
            let model = |row| match row {
                Some(ordinal) => Some(SelectedModel::Catalogue { ordinal }),
                None => self
                    .call
                    .uncatalogued_model(&self.rt, obs, &target.upstream_model)
                    .map(|ordinal| SelectedModel::Uncatalogued { ordinal }),
            };
            if let (Some(config), Some((generation, target_slot, public, row))) = (config, self.selected)
                && let Some(model) = model(row)
            {
                return obs.attempt(config, generation, target_slot, public, model);
            }
            obs.discard();
            None
        })
    }

    /// Ends once the attempt's own client left and its usage is not waited for any longer.
    async fn client_left(&self, usage: &UsageSink, drain_until: &mut Option<tokio::time::Instant>) {
        cancelled(self.cancel.as_ref()).await;
        // A request already on its way is read like its response.
        if self.drains && usage.sent() {
            let until = tokio::time::Instant::now() + websocket::DRAIN_WITHIN;
            tokio::time::sleep_until(*drain_until.insert(until)).await;
        }
    }
}
