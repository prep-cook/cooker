//! Client delivery of an attempt's response stream, up to and past commitment.

use super::*;

/// One attempt's client delivery.
pub(super) struct Delivery {
    pub(super) observation: Option<Arc<crate::observability::capture::dispatcher::Exchange>>,
    pub(super) handle: Writer,
    pub(super) egress: Egress,
    pub(super) reader: Reader,
    /// Set once the stream's terminal was read: whether the egress delivered a terminal
    /// record. A terminal without one closes the body abnormally.
    pub(super) ended: Option<bool>,
    pub(super) native: Option<Arc<std::sync::Mutex<NativeObservation>>>,
    /// The attempt's settlement gate: the body's last bytes (a terminal record's frame, or
    /// its end) are produced only once it opens.
    pub(super) gate: Option<watch::Receiver<bool>>,
    pub(super) publication: Option<Arc<Publication>>,
    /// A routed attempt's usage alone is not a deliverable answer before commitment.
    pub(super) router_precommit: bool,
    /// The body's share of the attempt's streams.
    pub(super) units: Option<resume::Units>,
    pub(super) streams: Arc<Streams>,
    /// The kinds of the records output before commitment, which the observation gets once the
    /// client does. `None` once committed.
    pub(super) uncommitted: Option<Vec<u32>>,
}

impl Delivery {
    /// The commitment point: encodes records until the egress emits deliverable bytes. An
    /// `error` record ends the attempt before it reaches the egress, so a failed attempt
    /// never commits. Neither does one whose producer already failed when those bytes are
    /// ready; a later failure ends the committed body instead.
    // Deferred JSON, including an empty pending 202, commits only at its validated,
    // settled Done record, not at the first document chunk.
    pub(super) async fn first(&mut self) -> Result<Vec<Bytes>, Uncommitted> {
        let deferred = matches!(self.egress, Egress::Deferred(_));
        let mut out = Vec::new();
        loop {
            let lease = match self.reader.next().await {
                Some(Read::Record(lease)) if lease.record().kind == Kind::Error as u32 => {
                    return Err(Uncommitted::Error);
                }
                // A buffered body commits at its `done`, after the debit.
                Some(Read::Record(lease)) if lease.record().kind == Kind::Done as u32 => {
                    if let Some(native) = &self.native {
                        // A rejected echo cannot commit, but its reported usage still settles.
                        passed(&mut self.gate).await;
                        if matches!(
                            *native.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                            NativeObservation::Repair { .. }
                        ) {
                            return Err(Uncommitted::Error);
                        }
                    }
                    if let Some(publication) = &self.publication {
                        publication.reserve();
                    }
                    passed(&mut self.gate).await;
                    lease
                }
                Some(Read::Record(lease)) => lease,
                Some(Read::Terminal(terminal)) => return Err(Uncommitted::Terminal(terminal)),
                None => return Err(Uncommitted::Terminal(Terminal::ProducerLost)),
            };
            let done = lease.record().kind == Kind::Done as u32;
            self.advance(lease, &mut out).map_err(Uncommitted::Codec)?;
            if deferred && done {
                self.egress.finish().map_err(Uncommitted::Codec)?;
                self.ended = Some(true);
                return Ok(out);
            }
            if !deferred && !out.is_empty() {
                if let Some(terminal) = self.handle.cancelled().now_or_never()
                    && terminal != Terminal::Done
                {
                    return Err(Uncommitted::Terminal(terminal));
                }
                if let Some(publication) = self.publication.take() {
                    publication.reserve();
                }
                return Ok(out);
            }
        }
    }

    /// The first output goes to the client: the observation gets its records.
    pub(super) fn committed(&mut self) {
        let kinds = self.uncommitted.take().unwrap_or_default();
        if let Some(obs) = &self.observation {
            kinds.into_iter().for_each(|kind| obs.emission(kind));
        }
    }

    pub(super) fn advance(&mut self, lease: ck_stream::Lease, out: &mut impl Extend<Bytes>) -> codec::Result<()> {
        let Self {
            handle,
            egress,
            units,
            router_precommit,
            uncommitted,
            ..
        } = self;
        if *router_precommit && lease.record().kind == Kind::Usage as u32 {
            // Advance the codec sequence without letting usage alone commit the route.
            return egress.advance(handle, lease, |_| Ok(()));
        }
        let kind = lease.record().kind;
        egress.advance(handle, lease, |output| {
            match (&mut *uncommitted, &self.observation) {
                (Some(kinds), _) => kinds.push(kind),
                (None, Some(obs)) => obs.emission(kind),
                (None, None) => {}
            }
            *router_precommit = false;
            if let Some(units) = units {
                return units.push(&output, out).map_err(codec::Error::Storage);
            }
            let mut bytes = Vec::with_capacity(output.len());
            while bytes.len() < output.len() {
                bytes.extend_from_slice(output.chunk(bytes.len()).map_err(codec::Error::Storage)?);
            }
            out.extend([Bytes::from(bytes)]);
            Ok(())
        })
    }

    pub(super) async fn wait_for_terminal(&mut self, kind: u32) {
        if kind == Kind::Done as u32 || kind == Kind::Error as u32 || kind == Kind::Cancelled as u32 {
            passed(&mut self.gate).await;
        }
    }

    /// The next body bytes; `None` at the end, `Some(Err)` to close the body abnormally.
    pub(super) async fn next(
        &mut self,
        pending: &mut std::collections::VecDeque<Bytes>,
    ) -> Option<Result<Bytes, std::io::Error>> {
        loop {
            if let Some(bytes) = pending.pop_front() {
                return Some(Ok(bytes));
            }
            // Every ending waits for the debit, not only `done`: the body's end is the
            // client's completion, however the stream ended. A clean end follows a terminal
            // record, which already passed the gate below.
            match self.ended {
                Some(true) => return None,
                Some(false) => {
                    passed(&mut self.gate).await;
                    self.ended = Some(true);
                    return Some(Err(std::io::Error::other("the stream ended without its terminal")));
                }
                None => {}
            }
            match self.reader.next().await {
                Some(Read::Record(lease)) => {
                    // A terminal record's frame (`[DONE]`, the error frame) is the body's
                    // last bytes.
                    self.wait_for_terminal(lease.record().kind).await;
                    if self.advance(lease, pending).is_err() {
                        self.ended = Some(false);
                    }
                }
                Some(Read::Terminal(_)) => self.ended = Some(self.egress.finish().is_ok()),
                None => self.ended = Some(false),
            }
        }
    }

    /// The committed response. Dropping its body releases the reader and the body's share of the
    /// streams; whether that also ends the attempt is the request's (`serve`).
    pub(super) fn respond(self, first: Vec<Bytes>, framing: resume::Framing) -> Response {
        let (status, content_type) = self.egress.response_head(framing);
        let body = if first.is_empty() && self.ended == Some(true) {
            Body::empty()
        } else {
            Body::from_stream(futures_util::stream::unfold(
                (self, std::collections::VecDeque::from(first)),
                |(mut delivery, mut pending)| async move {
                    let item = delivery.next(&mut pending).await?;
                    Some((item, (delivery, pending)))
                },
            ))
        };
        (status, [(header::CONTENT_TYPE, content_type)], body).into_response()
    }
}

/// Why delivery returned before the first deliverable byte.
#[derive(Debug)]
pub(super) enum Uncommitted {
    /// The stream published an `error` record: an upstream or producer failure.
    Error,
    /// The stream ended with this terminal before its first deliverable bytes were ready.
    Terminal(Terminal),
    /// The egress failed: storage, or a gateway defect.
    Codec(codec::Error),
}

/// Waits until `gate` is decided; a gate whose sender went away is decided too.
async fn passed(gate: &mut Option<watch::Receiver<bool>>) {
    if let Some(gate) = gate {
        let _ = gate.wait_for(|decided| *decided).await;
    }
}

pub(super) fn response_egress(
    handle: &mut Writer,
    turn: Turn,
    operation: Operation,
    view: codec::RequestView<'_>,
    stream: bool,
    shown: Option<&str>,
) -> codec::Result<Egress> {
    let mode = if stream {
        codec::BodyMode::Streaming
    } else {
        codec::BodyMode::Buffered
    };
    let mut egress = client::responses_egress(handle, turn.local_id(), operation, mode)?;
    if operation == Operation::Generate {
        egress.echo(handle, view)?;
        if let Some(previous) = turn.previous {
            egress.show_previous(ck_provider::codec::event::LocalId::new(&previous.text())?);
        }
    }
    if let Some(shown) = shown {
        egress.show_model(shown);
    }
    if turn.stored {
        egress.show_stored();
    }
    if turn.background && operation == Operation::Generate {
        egress.show_background();
    }
    Ok(Egress::Responses(egress))
}

/// Re-render the retained canonical response, using its own request to echo client fields.
pub(crate) async fn retrieve_response(rt: &Runtime, stored: StoredTurn) -> codec::Result<Response> {
    let StoredTurn {
        streams, turn, shown, ..
    } = stored;
    let store = &*rt.streams;
    let owned = rebuild(store, &streams.upload, Operation::Generate)?;
    let mut handle = streams.response.allocator();
    let reader = store.egress_reader(handle.id(), 0)?;
    let egress = response_egress(
        &mut handle,
        turn,
        Operation::Generate,
        owned.view(),
        false,
        shown.as_deref(),
    )?;
    let mut delivery = Delivery {
        observation: None,
        uncommitted: None,
        handle,
        reader,
        egress,
        ended: None,
        gate: None,
        native: None,
        publication: None,
        router_precommit: false,
        units: None,
        streams,
    };
    let first = delivery.first().await.map_err(|reason| match reason {
        Uncommitted::Codec(error) => error,
        Uncommitted::Terminal(Terminal::Gone) => ck_stream::Error::Gone.into(),
        Uncommitted::Terminal(Terminal::StorageExhausted) => ck_stream::Error::StorageExhausted.into(),
        Uncommitted::Error | Uncommitted::Terminal(_) => codec::Error::Truncated,
    })?;
    Ok(delivery.respond(first, resume::Framing::Json))
}
