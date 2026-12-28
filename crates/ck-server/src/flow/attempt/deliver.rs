//! An attempt after its start: the refusal of its upstream, or its first output to the client.

use super::*;
use crate::flow::finalizer::StartRefusal;

impl Run<'_> {
    // Only ordinary HTTP answers support transport resume.
    pub(super) fn supports_resume(&self) -> bool {
        !self.call.protocol.is_deferred() && self.call.socket.is_none()
    }

    pub(super) fn router_precommit(&self) -> bool {
        self.router_tokens.is_some() && self.call.protocol == Protocol::Chat && self.call.stream
    }

    /// The upstream refused before answering. The attempt settles before its result reaches
    /// selection.
    pub(super) async fn refused_start(
        &mut self,
        mut flight: Flight,
        (error, rejection): StartRefusal,
        ask: Ask<'_>,
        sent: &mut bool,
    ) -> Ran {
        let _ = flight.settled().await;
        if error.status == 426 && self.warms_up() {
            // The upstream has no socket to warm up, which is no result of the account: its lease
            // goes without one.
            drop(flight.lease.take());
            return Ran::Committed(self.warm_up());
        }
        if ck_provider::pipeline::refused_local_count(&error) {
            // An account without a counting endpoint is a neutral skip, not a retry.
            return Ran::Skip(error, flight.lease.take());
        }
        flight.lease.mark_started(sent);
        if rejected_native(flight.native.as_ref()) {
            return Ran::Repair(flight.lease.take());
        }
        match failed(error, flight.lease.take()) {
            Ran::Failed(error, lease, _) if !ask.repair && !self.private && !self.owner_ended() => {
                let pick = rejection
                    .and_then(|r| CountRejection::at(self, self.number, &lease.candidate.credential, ask.row, r));
                Ran::Failed(error, lease, pick)
            }
            other => other,
        }
    }

    /// Waits for the first deliverable output, which commits the attempt, and begins the
    /// client's response with it.
    pub(super) async fn deliver(
        &self,
        mut flight: Flight,
        mut delivery: Delivery,
        framing: resume::Framing,
        identity: Identity,
        shown: Option<&str>,
    ) -> Ran {
        let first = match delivery.first().await {
            Ok(first) => first,
            Err(reason) => {
                // An egress defect stops the producer, which would otherwise run on unread.
                if matches!(reason, Uncommitted::Codec(_)) {
                    delivery.handle.finish(Terminal::Cancelled);
                }
                let settled = flight.settled().await;
                if rejected_native(flight.native.as_ref()) {
                    return Ran::Repair(flight.lease.take());
                }
                return failed(uncommitted_error(reason, settled), flight.lease.take());
            }
        };
        delivery.committed();
        // A good first response answers a bounded window's probe now; the finalizer reports the
        // producer's outcome.
        flight.lease.accepted();
        flight.lease.hand_over();
        let id = delivery
            .units
            .is_some()
            .then(|| self.register(&delivery, framing, identity, shown))
            .flatten();
        let mut response = delivery.respond(first, framing);
        if self.supports_resume() {
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        if let Some(id) = id {
            resume::headers(response.headers_mut(), id, resume::Cursor::start(framing));
        }
        Ran::Committed(response)
    }

    /// Registers the committed stream for clients that resume it.
    fn register(
        &self,
        delivery: &Delivery,
        framing: resume::Framing,
        identity: Identity,
        shown: Option<&str>,
    ) -> Option<resume::StreamId> {
        self.rt.stream_resumes.register(
            self.rt.streams.limits().header_slots as usize,
            self.call.scope.clone(),
            resume::Committed {
                protocol: self.call.protocol,
                framing,
                identity,
                include_usage: self.include_usage,
                router_precommit: self.router_precommit(),
                turn: self.turn,
                shown: shown.map(Into::into),
                streams: delivery.streams.clone(),
                gate: delivery.gate.clone(),
            },
        )
    }

    /// What the upstream's status and headers add to the client's response.
    pub(super) fn upstream_head(
        &self,
        response: &mut Response,
        provider: &str,
        upstream_status: u16,
        upstream_headers: &HeaderMap,
    ) {
        if self.call.protocol == Protocol::DeferredPoll && upstream_status == 202 {
            *response.status_mut() = StatusCode::ACCEPTED;
        }
        if !self.call.protocol.is_deferred() {
            // The filtered upstream headers sent at commitment; the response's own headers win.
            let sent = respond::sent_upstream_headers(&self.config, provider, upstream_headers);
            let own = std::mem::replace(response.headers_mut(), sent);
            response.headers_mut().extend(own);
        }
    }
}
