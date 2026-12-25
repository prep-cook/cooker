//! An attempt before its dispatch: the request fenced for its target, and its response stream.

use super::*;

/// An attempt that is ready to send. Dropped whole, its document goes after its stream handles.
pub(super) struct Prepared {
    pub(super) identity: Identity,
    pub(super) capability: Option<ck_provider::exec::ResolvedModel>,
    pub(super) response: Writer,
    pub(super) output: DataRef,
    pub(super) usage_reader: Reader,
    pub(super) readers: ResponseReaders,
    pub(super) fenced: codec::Fenced,
}

/// Why an attempt was not sent.
pub(super) enum Unsent {
    /// The destination does not take the request; another may.
    Skip(ExecError),
    Stop(ExecError),
}

impl Unsent {
    pub(super) fn with(self, lease: Lease) -> Ran {
        match self {
            Unsent::Skip(error) => Ran::Skip(error, lease),
            Unsent::Stop(error) => Ran::Stop(error, lease),
        }
    }
}

impl Run<'_> {
    /// Fences the request for `candidate` and opens the response stream. The other reader is
    /// the client's.
    pub(super) fn prepare_attempt(
        &mut self,
        candidate: &ProviderCandidate,
        upstream: &str,
    ) -> Result<(Prepared, Reader), Unsent> {
        let identity = Identity {
            request_id: self.request_id,
            stream_id: local_id(),
            attempt: u64::from(self.number),
            direction: Direction::Response,
        };
        let capability = self.target_capability(candidate, upstream);
        let fenced = self.fence(&candidate.credential, upstream, capability.as_ref(), identity)?;
        // The attempt's output, resolved here into the stream handles ck-provider takes.
        let store = &*self.rt.streams;
        let mut response = store
            .create_dependent(&self.upload.0)
            .map_err(|error| Unsent::Stop(stored(&error)))?;
        let output = DataRef {
            kind: DataKind::Document,
            purpose: Purpose::AttemptOutput,
            source: response.id(),
            after: 0,
            generation: response.id(),
        };
        let readers = (|| {
            Ok::<_, ck_stream::Error>((
                store.reader(output.source, output.after)?,
                store.reader(output.source, output.after)?,
                store.reader(output.source, output.after)?,
                store.egress_reader(output.source, output.after)?,
            ))
        })();
        let (producer, ingress, usage_reader, client_reader) = match readers {
            Ok(readers) => readers,
            Err(error) => {
                response.finish(Terminal::Gone);
                return Err(Unsent::Stop(stored(&error)));
            }
        };
        let prepared = Prepared {
            identity,
            capability,
            fenced,
            response,
            output,
            readers: ResponseReaders { producer, ingress },
            usage_reader,
        };
        Ok((prepared, client_reader))
    }

    /// This attempt's fence, for its own credential and model.
    fn fence(
        &mut self,
        credential: &Arc<ck_provider::credential::Credential>,
        upstream: &str,
        capability: Option<&ck_provider::exec::ResolvedModel>,
        identity: Identity,
    ) -> Result<codec::Fenced, Unsent> {
        let rt = self.rt;
        let mut owned = match self.owned.take() {
            Some(owned) => owned,
            None => rebuild(&rt.streams, self.upload, self.call.protocol.operation())
                .map_err(|error| Unsent::Stop(codec_stop(error)))?,
        };
        if self.call.protocol.format() == Format::OpenAIResponse {
            self.withhold_foreign(&mut owned, credential)
                .map_err(|error| Unsent::Skip(skip(&error)))?;
            responses_state::withdraw_background(&mut owned.document)
                .map_err(|error| Unsent::Stop(codec_stop(error)))?;
        }
        let attempt = Attempt {
            credential,
            cfg: &self.config,
            model: upstream,
            headers: &self.call.headers,
            resolved_model: capability,
            identity,
        };
        owned
            .fence(|view| rt.executors.refence(&attempt, view))
            .map_err(|refusal| {
                let (error, owned) = *refusal;
                self.owned = Some(owned);
                match error {
                    codec::Error::Unsupported | codec::Error::Schema | codec::Error::MaxTokensRequired => {
                        Unsent::Skip(skip(&error))
                    }
                    error => Unsent::Stop(codec_stop(error)),
                }
            })
    }

    /// Drops the reasoning another account produced, or refuses the request that depends on it.
    fn withhold_foreign(
        &self,
        owned: &mut OwnedRequest,
        credential: &ck_provider::credential::Credential,
    ) -> codec::Result<()> {
        let producer = provenance::Producer {
            provider: &credential.provider,
            credential: &credential.id,
        };
        match provenance::admit(&owned.document, producer)? {
            provenance::Admission::Keep => Ok(()),
            provenance::Admission::Drop => {
                tracing::info!(
                    target: "ck_dispatch",
                    request_id = %self.request.id(),
                    auth_index = %ck_provider::credentials::auth_index(credential),
                    provider = %credential.provider,
                    "reasoning from another account withheld"
                );
                provenance::drop_foreign(&mut self.upload.0.allocator(), &mut owned.document, producer)
            }
            provenance::Admission::Refuse => Err(codec::Error::Unsupported),
        }
    }

    /// The client's encoder; a private attempt has none.
    pub(super) fn egress(
        &self,
        handle: &mut Writer,
        prepared: &Prepared,
        framing: resume::Framing,
        shown: Option<&str>,
    ) -> codec::Result<Option<Egress>> {
        if self.private {
            return Ok(None);
        }
        let protocol = self.call.protocol;
        if let Some(turn) = self.turn {
            let view = prepared.fenced.validated().view();
            return response_egress(handle, turn, protocol.operation(), view, self.call.stream, shown).map(Some);
        }
        protocol
            .egress(handle, prepared.identity, framing, self.include_usage, shown)
            .map(Some)
    }
}
