use std::time::{Duration, Instant};

use ck_stream::Writer;

use crate::{
    boundary,
    codec::{
        self, Error, ResponseIngress, Result,
        event::{Direction, Emitter, Identity, Kind, LocalId, Scope},
        media::Publisher,
        source::Source,
    },
};

/// One finite HTTP audio entity. Partial chunks live in mapped scratch until the
/// chunk ceiling or a flush. Owners schedule `flush_deadline` and flush immediately
/// when client egress is waiting; transport read boundaries do not end chunks.
pub struct Ingress {
    owner: u64,
    emitter: Emitter,
    publisher: Publisher,
    held: Source,
    since: Option<Instant>,
    received: u64,
    declared: Option<u64>,
    limit: u64,
    closed: bool,
}

impl Ingress {
    /// Called only for a successful HTTP response. Preserve the supplied content
    /// type exactly, including parameters; absence does not imply a default MIME.
    pub fn new(
        owner: &mut Writer,
        identity: Identity,
        content_type: Option<&str>,
        declared: Option<u64>,
        limit: u64,
    ) -> Result<Self> {
        Self::entity(owner, identity, "audio", content_type, declared, limit)
    }

    pub(crate) fn entity(
        owner: &mut Writer,
        identity: Identity,
        kind: &'static str,
        content_type: Option<&str>,
        declared: Option<u64>,
        limit: u64,
    ) -> Result<Self> {
        if identity.direction != Direction::Response {
            return Err(Error::Schema);
        }
        let mut emitter = Emitter::new(identity);
        if declared.is_some_and(|length| length > limit) {
            codec::upstream_failure(&mut emitter, owner, 502, "upstream")?;
            return Err(Error::EventTooLarge);
        }
        emitter.emit(
            owner,
            Kind::ResponseStart,
            Scope::default(),
            |e| {
                e.bytes(b",\"id\":")?;
                e.string(kind)?;
                e.bytes(b",\"model\":\"\",\"created\":0")
            },
            |e| e.bytes(b",\"synthetic\":[\"id\",\"model\",\"created\"]"),
        )?;
        let publisher = Publisher::start(
            &mut emitter,
            owner,
            Scope {
                media_id: Some(LocalId::new("m0")?),
                ..Scope::default()
            },
            |e| {
                e.bytes(b",\"kind\":")?;
                e.string(kind)?;
                e.bytes(b",\"encoding\":\"base64\"")?;
                if let Some(mime) = content_type {
                    e.bytes(b",\"mime\":")?;
                    e.string(mime)?;
                }
                Ok(())
            },
        )?;
        Ok(Self {
            owner: owner.id(),
            emitter,
            publisher,
            held: Source::new(owner)?,
            since: None,
            received: 0,
            declared,
            limit,
            closed: false,
        })
    }

    fn publish(&mut self, owner: &mut Writer) -> Result<()> {
        let span = self.held.whole();
        if !span.is_empty() {
            let held = &self.held;
            self.publisher
                .collect(&mut self.emitter, owner, |emit| held.visit(span, emit))?;
            self.held.release_before(span.end)?;
        }
        self.since = None;
        Ok(())
    }

    fn report<T>(&mut self, owner: &mut Writer, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            self.closed = true;
            if !matches!(error, Error::Storage(_)) {
                self.publish(owner)?;
                codec::upstream_failure(&mut self.emitter, owner, 502, "upstream")?;
            }
        }
        result
    }
}

impl ResponseIngress for Ingress {
    fn flush_deadline(&self) -> Option<Instant> {
        self.since.map(|since| since + Duration::from_millis(100))
    }

    fn advance(&mut self, owner: &mut Writer, mut bytes: &[u8]) -> Result<()> {
        boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            if bytes.len() as u64 > self.limit.saturating_sub(self.received) {
                return Err(Error::EventTooLarge);
            }
            if self
                .declared
                .is_some_and(|length| bytes.len() as u64 > length.saturating_sub(self.received))
            {
                return Err(Error::Schema);
            }
            if bytes.is_empty() || self.flush_deadline().is_some_and(|deadline| owner.now() >= deadline) {
                self.publish(owner)?;
            }
            while !bytes.is_empty() {
                let capacity = self.publisher.capacity(&self.emitter)?;
                let held = self.held.whole().len() as usize;
                let count = bytes.len().min(capacity - held);
                self.since.get_or_insert_with(|| owner.now());
                self.held.push_bytes(owner, &bytes[..count])?;
                self.received += count as u64;
                bytes = &bytes[count..];
                if held + count == capacity {
                    self.publish(owner)?;
                }
            }
            Ok(())
        })();
        self.report(owner, result)
    }

    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            if self.declared.is_some_and(|length| length != self.received) {
                return Err(Error::Truncated);
            }
            self.publish(owner)?;
            self.publisher.end(&mut self.emitter, owner)?;
            self.emitter
                .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
            Ok(())
        })();
        let result = self.report(owner, result);
        self.closed = true;
        result
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        self.publish(owner)?;
        codec::upstream_failure(&mut self.emitter, owner, status, scope)
    }
}
