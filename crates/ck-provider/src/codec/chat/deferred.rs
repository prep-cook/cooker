//! Buffered wire responses for native deferred Chat (546ca49d `ck-exec/src/xai_deferred.rs`).
//! The client receives the original entity. Accounting reads the same Chat usage as a normal
//! completion, but publishes only when the job ledger awards this poll the settlement.
use super::accounting::Accounting;
use crate::codec::{
    self, Error, ResponseIngress, Result,
    document::{Document, Value, pending::Pending},
    event::{Direction, Emitter, Identity, Kind, LocalId, Scope},
    media::Publisher,
    video::Ledger,
};
use ck_stream::Writer;

pub(crate) enum Phase {
    Created,
    Pending(String),
    Completed(String),
}

pub struct Ingress {
    owner: u64,
    input: Option<Pending>,
    phase: Phase,
    ledger: Box<dyn Ledger>,
    emitter: Emitter,
    closed: bool,
}

impl Ingress {
    pub(crate) fn new(
        owner: &mut Writer,
        identity: Identity,
        phase: Phase,
        ledger: Box<dyn Ledger>,
        limit: u64,
    ) -> Result<Self> {
        if identity.direction != Direction::Response {
            return Err(Error::Schema);
        }
        Ok(Self {
            owner: owner.id(),
            input: if matches!(phase, Phase::Pending(_)) {
                None
            } else {
                Some(Pending::new(owner, limit)?)
            },
            phase,
            ledger,
            emitter: Emitter::new(identity),
            closed: false,
        })
    }

    fn finish_body(&mut self, owner: &mut Writer) -> Result<()> {
        let mut input = self.input.take();
        if let Some(input) = &mut input {
            input.finish()?;
        }
        let doc = input.as_ref().map(|input| &input.document);
        let bad_create = "Deferred completion creation did not return a request_id.";
        let bad_poll = "Deferred completion failed or returned an invalid response.";
        let job = match &self.phase {
            Phase::Created => {
                let doc = doc.ok_or(Error::Schema)?;
                let id = match doc.member(doc.root(), "request_id")? {
                    Some(node) if matches!(doc.node(node)?.value, Value::String(_)) => {
                        let mut value = String::new();
                        let mut chars = doc.chars(node)?;
                        while let Some(c) = chars.next_scalar()? {
                            value.push(c);
                        }
                        value
                    }
                    _ => String::new(),
                };
                if id.trim().is_empty() {
                    return self.invalid(owner, bad_create);
                }
                id
            }
            Phase::Pending(id) => id.clone(),
            Phase::Completed(id) => {
                let doc = doc.ok_or(Error::Schema)?;
                let Some(choices) = doc.member(doc.root(), "choices")? else {
                    return self.invalid(owner, bad_poll);
                };
                if !matches!(doc.node(choices)?.value, Value::Array) {
                    return self.invalid(owner, bad_poll);
                }
                id.clone()
            }
        };
        let mut accounting = Accounting::default();
        let reported = if matches!(self.phase, Phase::Completed(_))
            && let Some(doc) = doc
            && let Some(usage) = doc.member(doc.root(), "usage")?
            && matches!(doc.node(usage)?.value, Value::Object)
        {
            accounting.update_deferred(owner, doc, usage)?
        } else {
            false
        };
        self.start_response(owner, doc, &job)?;
        // The old endpoint returned the provider's entity byte for byte, even after a poll
        // already charged the job. The media lifetime carries those bytes independently of usage.
        let scope = Scope {
            media_id: Some(LocalId::new("m0")?),
            ..Scope::default()
        };
        let mut body = Publisher::start(&mut self.emitter, owner, scope, |e| {
            e.bytes(b",\"kind\":\"document\",\"encoding\":\"base64\",\"mime\":\"application/json\"")
        })?;
        if let Some(doc) = doc {
            let raw = doc.input();
            body.collect(&mut self.emitter, owner, |emit| raw.visit(raw.whole(), emit))?;
        }
        body.end(&mut self.emitter, owner)?;
        if matches!(self.phase, Phase::Created) {
            self.ledger.accepted(&job);
        } else if reported {
            self.ledger.charge(&job, &mut || {
                accounting.emit(owner, &mut self.emitter, Scope::default(), true)
            })?;
        }
        self.emitter
            .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
        Ok(())
    }

    fn start_response(&mut self, owner: &mut Writer, doc: Option<&Document>, job: &str) -> Result<()> {
        let model = match doc {
            Some(doc) => doc.member(doc.root(), "model")?.map(|node| (doc, node)),
            None => None,
        };
        self.emitter.emit(
            owner,
            Kind::ResponseStart,
            Scope::default(),
            |e| {
                e.bytes(b",\"id\":")?;
                e.string(job)?;
                e.bytes(b",\"created\":0,\"model\":")?;
                match model {
                    Some((doc, node)) if matches!(doc.node(node)?.value, Value::String(_)) => doc.write(node, e),
                    _ => e.string(""),
                }
            },
            |e| e.bytes(b",\"synthetic\":[\"created\"]"),
        )?;
        Ok(())
    }

    fn report(&mut self, owner: &mut Writer, result: Result<()>) -> Result<()> {
        if let Err(error) = result {
            self.closed = true;
            if !matches!(error, Error::Storage(_)) {
                let message = match self.phase {
                    Phase::Created => "Deferred completion creation did not return a request_id.",
                    _ => "Deferred completion failed or returned an invalid response.",
                };
                self.invalid(owner, message)?;
            }
            return Err(error);
        }
        Ok(())
    }

    fn invalid(&mut self, owner: &mut Writer, message: &str) -> Result<()> {
        self.emitter.emit(
            owner,
            Kind::Error,
            Scope::default(),
            |e| {
                e.bytes(b",\"code\":\"stream.invalid_input\",\"status\":502,\"scope\":\"request\",\"message\":")?;
                e.string(message)
            },
            |_| Ok(()),
        )?;
        Ok(())
    }
}

impl ResponseIngress for Ingress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        None
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        let result = self.input.as_mut().map_or(Ok(()), |input| input.advance(owner, bytes));
        self.report(owner, result)
    }

    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        let result = self.finish_body(owner);
        self.closed = true;
        self.report(owner, result)
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, _: &'static str) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        codec::upstream_failure(&mut self.emitter, owner, status, "request")
    }
}
