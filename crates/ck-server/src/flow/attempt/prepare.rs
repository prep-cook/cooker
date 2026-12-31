//! An attempt before its dispatch: the request fenced for its target, and its response stream.

use super::*;

/// An attempt that is ready to send. Dropped whole, its document goes after its stream handles.
pub(super) struct Prepared {
    pub(super) identity: Identity,
    pub(super) capability: Option<ck_provider::exec::ResolvedModel>,
    pub(super) response: Writer,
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
        let store = &*self.rt.streams;
        let mut response = store
            .create_dependent(&self.upload.0)
            .map_err(|error| Unsent::Stop(ExecError::stored(&error)))?;
        let id = response.id();
        let readers = (|| {
            Ok::<_, ck_stream::Error>((
                store.reader(id, 0)?,
                store.reader(id, 0)?,
                store.reader(id, 0)?,
                store.egress_reader(id, 0)?,
            ))
        })();
        let (producer, ingress, usage_reader, client_reader) = match readers {
            Ok(readers) => readers,
            Err(error) => {
                response.finish(Terminal::Gone);
                return Err(Unsent::Stop(ExecError::stored(&error)));
            }
        };
        let prepared = Prepared {
            identity,
            capability,
            fenced,
            response,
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
        let mut rewritten = false;
        if self.call.protocol.format() == Format::OpenAIResponse {
            if credential.provider == ck_provider::gemini_exec::PROVIDER {
                rewritten = ck_provider::gemini_exec::prepare_compaction(
                    &mut self.upload.0.allocator(),
                    &mut owned.document,
                    self.call.protocol.operation(),
                )
                .map_err(|error| match error {
                    codec::Error::Storage(_) => Unsent::Stop(codec_stop(error)),
                    _ => Unsent::Skip(skip(&error)),
                })?;
            }
            self.withhold_foreign(&mut owned, credential)
                .map_err(|error| match error {
                    codec::Error::Storage(_) => Unsent::Stop(codec_stop(error)),
                    _ => Unsent::Skip(skip(&error)),
                })?;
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
            .fence(|view| rt.executors.refence_client(&attempt, view, &self.call.body))
            .map_err(|refusal| {
                let (error, owned) = *refusal;
                // An incompatible attempt must not change the next candidate's history.
                if !rewritten {
                    self.owned = Some(owned);
                }
                match error {
                    codec::Error::Unsupported
                    | codec::Error::UnsupportedParameter(_)
                    | codec::Error::UnsupportedClientFormat
                    | codec::Error::Schema
                    | codec::Error::MaxTokensRequired => Unsent::Skip(skip(&error)),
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
