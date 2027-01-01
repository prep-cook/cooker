//! One attempt: its fence, streams and finalizer, up to the byte that commits it.

use super::*;

mod deliver;
mod prepare;

use prepare::Prepared;

/// What one attempt asks of its candidate.
#[derive(Clone, Copy)]
pub(super) struct Ask<'a> {
    pub(super) upstream: &'a str,
    /// The configured row of `upstream`.
    pub(super) row: Option<usize>,
    /// The force-mapped alias the client sees as the response model.
    pub(super) shown: Option<&'a str>,
    /// Sends the history in full after the upstream did not confirm a native reference to it.
    pub(super) repair: bool,
}

/// The turn's side of an attempt whose finalizer runs.
struct Flight {
    lease: Held,
    outcome: oneshot::Receiver<super::finalizer::Settled>,
    native: Option<Arc<std::sync::Mutex<NativeObservation>>>,
}

impl Flight {
    async fn settled(&mut self) -> Result<Result<(), ExecError>, oneshot::error::RecvError> {
        let settled = (&mut self.outcome).await?;
        self.lease.job_submitted = settled.job_submitted;
        Ok(settled.result)
    }
}

/// Whether the attempt has to be repeated without its native reference.
fn rejected_native(native: Option<&Arc<std::sync::Mutex<NativeObservation>>>) -> bool {
    native.is_some_and(|observation| {
        matches!(
            *observation.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            NativeObservation::Repair { .. }
        )
    })
}

impl Run<'_> {
    /// One attempt: its own
    /// fence, response stream, completion and finalizer; then the start and the first
    /// deliverable byte, which commits it.
    pub(super) async fn attempt(&mut self, mut lease: Lease, ask: Ask<'_>, sent: &mut bool) -> Ran {
        let candidate = lease.begin_attempt();
        // A pool or a refreshed credential can contain a mix of priced and unpriced aliases.
        if !self.priced(&candidate, ask.upstream) {
            return Ran::Skip(candidates::no_price(), lease);
        }
        self.number += 1;
        let (prepared, client_reader) = match self.prepare_attempt(&candidate, ask.upstream) {
            Ok(prepared) => prepared,
            Err(unsent) => return unsent.with(lease),
        };
        let identity = prepared.identity;
        let mut handle = prepared.response.allocator();
        let framing = self.call.protocol.framing(self.call.stream, self.call.alt_sse);
        let egress = match self.egress(&mut handle, &prepared, framing, ask.shown) {
            Ok(egress) => egress,
            Err(error) => {
                // Moved out: the response stream goes first.
                let mut response = prepared.response;
                response.finish(Terminal::Gone);
                return Ran::Stop(codec_stop(error), lease);
            }
        };
        let (started, gate, publication, mut flight) = self.launch(lease, prepared, ask, *sent);
        let start = match started.await {
            Ok(Start::Storage(cause)) => return Ran::Stop(ExecError::stream(cause), flight.lease.take()),
            // Selection and provider execution run on different tasks. A credential may
            // be revoked in between, with no upstream response (or usage) to report.
            Ok(Start::Ended(terminal)) => {
                self.number -= 1;
                return Ran::Stop(ended(terminal), flight.lease.take());
            }
            Ok(Start::Unavailable) => {
                // Frees the trial place before the next pick, not when the attempt's task ends.
                drop(flight.lease.take());
                self.number -= 1;
                return Ran::Unavailable;
            }
            Ok(Start::Sent(start, lcp)) => {
                flight.lease.picked.lcp = lcp;
                *start
            }
            Err(_) => return Ran::Stop(defective(), flight.lease.take()),
        };
        let (streams, upstream_headers, upstream_status, native_exchange) = match start {
            Ok(started) => {
                flight.lease.mark_started(sent);
                started
            }
            Err(refusal) => return self.refused_start(flight, refusal, ask, sent).await,
        };
        let Some(egress) = egress else {
            return judged(handle, client_reader, flight, upstream_status).await;
        };
        let delivery = Delivery {
            observation: self.call.observation.clone(),
            uncommitted: self.call.observation.as_ref().map(|_| Vec::new()),
            handle,
            egress,
            reader: client_reader,
            ended: None,
            gate: Some(gate),
            native: if self.call.stream { None } else { flight.native.clone() },
            publication,
            router_precommit: self.router_precommit(),
            units: (self.supports_resume() && self.call.outlives_client(self.turn))
                .then(|| resume::Units::new(framing, resume::Cursor::start(framing))),
            streams,
        };
        let mut ran = self.deliver(flight, delivery, framing, identity, ask.shown).await;
        if let Ran::Committed(response) = &mut ran {
            if let Some(obs) = native_exchange {
                response.extensions_mut().insert(obs);
            }
            let provider = &candidate.credential.provider;
            self.upstream_head(response, provider, upstream_status, &upstream_headers);
        }
        ran
    }

    /// Binds the attempt to its target and hands it to its finalizer. Returns the finalizer's
    /// report of the start, the settlement gate, the publication and the turn's side of the attempt.
    fn launch(
        &self,
        mut lease: Lease,
        prepared: Prepared,
        ask: Ask<'_>,
        sent: bool,
    ) -> (
        oneshot::Receiver<Start>,
        watch::Receiver<bool>,
        Option<Arc<Publication>>,
        Flight,
    ) {
        let rt = self.rt;
        // Each send is its own dispatch.
        lease.redispatch();
        let target = Target {
            candidate: lease.candidate.clone(),
            upstream_model: Arc::from(ask.upstream),
            state_model: lease.execution_model.clone(),
            picked: lease.stamped(),
            capability: prepared.capability,
        };
        let bound = rt
            .control
            .attempt_under(self.request, self.admitted, self.number, target);
        let (started_tx, started_rx) = oneshot::channel();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let (settled_tx, settled_rx) = watch::channel(false);
        let (lease_tx, lease_rx) = oneshot::channel();
        let streams = Arc::new(Streams {
            response: prepared.response.allocator(),
            upload: self.upload.clone(),
        });
        let credential = &lease.candidate.credential;
        let producer = provenance::Producer {
            provider: &credential.provider,
            credential: &credential.id,
        };
        let publication = self.publication(&streams, producer, ask.shown);
        let job = self.finalizer(&lease, prepared.identity, ask, sent);
        let native = job.native.as_ref().map(|state| state.observation.clone());
        let drains = job.drains;
        rt.tasks.spawn(job.run(Parts {
            streams,
            publication: publication.clone(),
            wire: Wire {
                upload: self.upload.0.allocator(),
                response: prepared.response,
                readers: prepared.readers,
                fenced: prepared.fenced,
            },
            usage_reader: prepared.usage_reader,
            attempt: bound,
            started: started_tx,
            outcome: outcome_tx,
            settled: settled_tx,
            lease: lease_rx,
        }));
        let flight = Flight {
            lease: Held::new(lease, lease_tx, drains),
            outcome: outcome_rx,
            native,
        };
        (started_rx, settled_rx, publication, flight)
    }

    /// The publication of a turn that is stored, or that a socket's next turn may refer to.
    pub(super) fn publication(
        &self,
        streams: &Arc<Streams>,
        producer: provenance::Producer<'_>,
        shown: Option<&str>,
    ) -> Option<Arc<Publication>> {
        let turn = self.turn.filter(|turn| turn.stored || self.call.socket.is_some())?;
        let claim = match &self.cancel {
            Some(cancel) if turn.background && self.call.stream => Claim::Running {
                model: self.call.model.as_str().into(),
                cancel: cancel.clone(),
            },
            _ if turn.background => Claim::Queued,
            _ => Claim::Reserve,
        };
        Some(Arc::new(Publication::new(
            self.rt,
            self.call.scope.clone(),
            StoredTurn {
                streams: streams.clone(),
                turn,
                shown: shown.map(Into::into),
                provider: producer.provider.into(),
                credential: producer.credential.into(),
            },
            claim,
            self.call
                .socket
                .as_ref()
                .filter(|_| !turn.stored)
                .map(|socket| socket.pin.clone()),
        )))
    }

    fn finalizer(&self, lease: &Lease, identity: Identity, ask: Ask<'_>, sent: bool) -> Finalizer {
        let credential = &lease.candidate.credential;
        let native_stream_eligible = self.call.stream
            && !self.private
            && !ask.repair
            && self.turn.is_some_and(|t| !t.background && t.previous.is_none());
        Finalizer {
            native_pick: (self.call.native_snapshot.is_some() && self.number == 1 && native_stream_eligible)
                .then_some((self.epoch, ask.row)),
            selected: self.observed_selection(credential, ask.row),
            native: self.native_attempt(&credential.provider, ask.repair),
            gemini_wire: self.call.gemini_wire(ask.shown, &credential.provider),
            previous: self.turn.and_then(|turn| turn.previous),
            cancel: self.cancel.clone(),
            drains: self.drains(),
            private: self.private,
            account_test: lease.account_test,
            http_only: self.router_tokens.is_some(),
            identity,
            call: self.call.clone(),
            config: self.config.clone(),
            rules: self.rules.clone(),
            routed: lease.routed.clone(),
            bind_dispatch: lease.bind_on_dispatch && !sent,
            derived_session: self.derived_session.clone(),
            line: attempt_log::line(self, self.number, lease.picked.pick, &lease.candidate, ask.upstream),
            rt: self.rt.clone(),
        }
    }

    /// Whether an attempt whose client left is read on for its usage: a socket's turn, or an HTTP
    /// request of a client key with a limit. A token count has no usage to wait for; a background
    /// response cancelled through the API and a judge stop at once.
    fn drains(&self) -> bool {
        self.call.socket.is_some()
            || self.admitted.limited()
                && !self.private
                && self.call.protocol.operation() != Operation::CountTokens
                && !self.turn.is_some_and(|turn| turn.background)
    }

    /// The native continuation state of an HTTP Responses attempt whose provider may keep one.
    fn native_attempt(&self, provider: &str, repair: bool) -> Option<NativeAttempt> {
        (matches!(self.call.protocol, Protocol::Responses { .. })
            && self.call.socket.is_none()
            && (ck_provider::openai_compat::handles(provider) || provider == "xai"))
            .then(|| NativeAttempt {
                allow_storage: !repair && self.turn.is_some_and(|turn| turn.stored),
                session_scope: if provider == ck_provider::xai::PROVIDER {
                    session::caller_scope(&self.call.caller)
                } else {
                    String::new()
                },
                ..Default::default()
            })
    }

    /// The selection as an observation names it: the store epoch, then the ordinals of the
    /// credential, the public model and the configured row.
    fn observed_selection(
        &self,
        sent: &ck_provider::credential::Credential,
        row: Option<usize>,
    ) -> Option<(u64, u32, u32, Option<u32>)> {
        self.call.observation.as_ref()?;
        // Not by pointer: a credits attempt sends a marked copy of the credential.
        let credential = self
            .credentials
            .as_ref()?
            .iter()
            .position(|c| c.id == sent.id && c.revision == sent.revision)?;
        let model = self.registry.ids().position(|id| id == self.call.model)?;
        Some((
            self.epoch,
            u32::try_from(credential + 1).ok()?,
            u32::try_from(model + 1).ok()?,
            row.and_then(|r| u32::try_from(r + 1).ok()),
        ))
    }
}

/// The grade a private judge's reply gives, once the attempt settled.
async fn judged(mut handle: Writer, mut reader: Reader, mut flight: Flight, status: u16) -> Ran {
    let grade = router::private_grade(&mut handle, &mut reader).await;
    if grade.is_err() {
        handle.finish(Terminal::Cancelled);
    }
    match flight.settled().await {
        Ok(Ok(())) => {
            flight.lease.take().complete(Selected::Success);
            Ran::Judged(grade.ok().flatten(), status)
        }
        Ok(Err(error)) => failed(error, flight.lease.take()),
        Err(_) => Ran::Stop(defective(), flight.lease.take()),
    }
}
