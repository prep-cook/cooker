//! The upstream's answer: its report to the waiting handler, and the end of its producer.

use ck_provider::executors::TurnCancel;
use ck_provider::pipeline::{ProducerFailure, Started};
use tokio::task::JoinHandle;

use super::*;

impl Finalizer {
    /// Reports the start of the attempt and waits for its end.
    pub(super) async fn answered(
        &self,
        target: &Target,
        answer: Result<(Started, Option<TurnCancel>), ExecError>,
        streams: &Arc<Streams>,
        started: oneshot::Sender<Start>,
        seen: &mut Progress<'_>,
    ) -> Result<(), ExecError> {
        match answer {
            Err(mut error) => {
                let c = &target.candidate.credential;
                if ck_provider::antigravity::handles(&c.provider)
                    && let Some(url) = ck_provider::antigravity::take_verification(&mut error)
                {
                    self.rt.store.note_verification(c, url);
                }
                self.report_refusal(&error, started, seen);
                Err(error)
            }
            Ok((begun, transport)) => {
                let producer = self.report_answer(target, begun, streams, started, seen);
                self.producer_end(producer, transport, streams, seen).await
            }
        }
    }

    /// Tells the handler that the upstream did not answer.
    pub(super) fn report_refusal(&self, error: &ExecError, started: oneshot::Sender<Start>, seen: &mut Progress<'_>) {
        if self.call.protocol == Protocol::Chat {
            seen.failure = AttemptFailure::rejected_start(error);
        }
        let rejection = self
            .call
            .count_snapshot
            .and_then(|_| match AttemptFailure::rejected_start(error)? {
                AttemptFailure::Rejection(proof) => Some(proof),
                _ => None,
            });
        let _ = started.send(Start::Sent(
            Box::new(Err((error.clone(), rejection))),
            seen.picked.lcp.take(),
        ));
    }

    /// Tells the handler that the upstream answered. Returns the producer's completion.
    pub(super) fn report_answer(
        &self,
        target: &Target,
        begun: Started,
        streams: &Arc<Streams>,
        started: oneshot::Sender<Start>,
        seen: &mut Progress<'_>,
    ) -> JoinHandle<Result<(), ProducerFailure>> {
        if let Some(telemetry) = &seen.telemetry {
            telemetry.arrived();
        }
        seen.answered = Some(begun.status);
        seen.reported_headers = usage_record::response_headers(self.rt.usage_queue(), &begun.headers);
        if let (Some(proof), Some(snapshot), Some((epoch, row))) = (
            begun.accepted_native_stream,
            self.call.native_snapshot,
            self.native_pick,
        ) {
            let credential = &target.candidate.credential;
            let admitted = admit_native(&self.rt, &self.config, snapshot, proof, epoch, credential, row);
            seen.logical = admitted.as_ref().map(|(_, n)| *n);
            seen.native_exchange = admitted.map(|(obs, _)| obs);
        }
        let _ = started.send(Start::Sent(
            Box::new(Ok((
                streams.clone(),
                begun.headers,
                begun.status,
                seen.native_exchange.clone(),
            ))),
            seen.picked.lcp.take(),
        ));
        drop(begun.stream);
        begun.producer.completion()
    }

    /// The producer's outcome. After its client left, an attempt that `drains` is read on first; a
    /// stop that finds it unfinished cuts the stream. An HTTP answer whose client left is an
    /// error, not a success, even if upstream completed it since.
    pub(super) async fn producer_end(
        &self,
        mut producer: JoinHandle<Result<(), ProducerFailure>>,
        transport: Option<TurnCancel>,
        streams: &Streams,
        seen: &mut Progress<'_>,
    ) -> Result<(), ExecError> {
        // Until its client leaves, only the shutdown's limit ends a committed HTTP stream.
        let stop = async {
            tokio::select! {
                biased;
                () = cancelled(self.cancel.as_ref()) => Terminal::Cancelled,
                () = self.rt.response_cut.cancelled() => Terminal::Shutdown,
            }
        };
        // The client left before the answer began: its end is then never a success.
        let left = self.call.socket.is_none() && seen.drain_until.is_some();
        tokio::select! {
            // An answer that ended before its client left is complete.
            biased;
            result = &mut producer, if !left => result.map_err(|_| producer_lost()).and_then(|r| r.map_err(|failed| {
                self.note_protocol_error(&failed, seen);
                failed.error
            })),
            terminal = stop => {
                let mut limit_passed = false;
                let drained = if self.drains {
                    let until = seen
                        .drain_until
                        .unwrap_or_else(|| tokio::time::Instant::now() + websocket::DRAIN_WITHIN);
                    // A shutdown ends a socket's turn when it starts, an HTTP answer at its limit.
                    let shutdown = match &self.call.socket {
                        Some(_) => &self.rt.response_shutdown,
                        None => &self.rt.response_cut,
                    };
                    let drained = websocket::drain(shutdown, transport.as_ref(), until, &mut producer).await;
                    limit_passed = drained.is_none() && !shutdown.is_cancelled();
                    drained
                } else {
                    None
                };
                let departed = self.drains && terminal == Terminal::Cancelled;
                let result = match drained {
                    Some(result) => result,
                    None => {
                        // First, or the producer may report the closed transport as its end.
                        streams.response.allocator().finish(terminal);
                        if let Some(transport) = transport {
                            transport.close();
                        }
                        producer.await
                    }
                };
                let cut = streams.response.cancelled().now_or_never();
                // An answer that ended as the limit passed is whole.
                seen.cut = (limit_passed || !self.drains) && cut == Some(Terminal::Cancelled);
                if self.call.socket.is_none() && (departed || cut == Some(Terminal::Cancelled)) {
                    return Err(ended(Terminal::Cancelled));
                }
                result.map_err(|_| producer_lost()).and_then(|r| r.map_err(|failed| failed.error))
            }
        }
    }

    /// Notes the protocol error an observed native stream ended with, unless its owner ended it.
    fn note_protocol_error(&self, failed: &ProducerFailure, seen: &mut Progress<'_>) {
        if seen.native_exchange.is_some() && !self.owner_ended() {
            seen.failure = failed.protocol_error.map(AttemptFailure::protocol);
        }
    }
}
