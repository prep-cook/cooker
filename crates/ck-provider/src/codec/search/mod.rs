//! Codex Alpha Search JSON ↔ the `alpha_search` operation value.
//!
//! This bounded document codec owns no transport or execution fence. Feed one HTTP body to
//! [`Decoder`], then use its mapped operation document at the request or response boundary.
//! `kind` and `value` are the `x_ck.operation` payload: the phase and, in `body`, the native
//! object as it came, since the members of a search are the client's and the upstream's business.
//! Model selection, prompt-cache stripping and HTTP status handling remain executor policy.

use ck_stream::{ScratchLease, Writer};

pub(in crate::codec) mod request;
pub mod response;
pub use response::Ingress;

use crate::{
    boundary,
    codec::{
        self, Error, Result,
        document::{Document, Value},
        encode,
        json::Scanner,
        source::Source,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Request,
    Result,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Result => "result",
        }
    }
}

/// Incremental syntax validation with payloads retained only in mapped storage. `finish`
/// consumes the decoder: an incomplete or invalid body cannot become a successful operation.
pub struct Decoder {
    source: Source,
    scanner: Scanner,
    phase: Phase,
    limit: u64,
    failed: bool,
}

impl Decoder {
    pub fn new(owner: &mut Writer, phase: Phase, limit: u64) -> Result<Self> {
        Ok(Self {
            source: Source::new(owner)?,
            scanner: Scanner::new(owner, limit)?,
            phase,
            limit,
            failed: false,
        })
    }

    pub fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        self.source.check_owner(owner)?;
        if self.failed {
            return Err(Error::Closed);
        }
        let result = (|| {
            if bytes.len() as u64 > self.limit.saturating_sub(self.source.len()) {
                return Err(Error::EventTooLarge);
            }
            self.source.push_bytes(owner, bytes)?;
            self.scanner.advance(&self.source)
        })();
        self.failed = result.is_err();
        result
    }

    pub fn finish(mut self, owner: &mut Writer) -> Result<Document> {
        self.source.check_owner(owner)?;
        if self.failed {
            return Err(Error::Closed);
        }
        self.scanner.finish(&self.source)?;
        let phase = self.phase;
        let native = Document::from_scanned(owner, self.source, self.scanner)?;
        object(&native, native.root())?;
        boundary::mapped(owner, |e| {
            e.bytes(b"{\"kind\":\"alpha_search\",\"value\":{\"phase\":")?;
            e.string(phase.name())?;
            e.bytes(b",\"body\":")?;
            native.write(native.root(), e)?;
            e.bytes(b"},\"x_ck\":{\"v\":1,\"original_protocol\":\"codex\"}}")
        })
    }
}

/// Whether `operation` is a search request a destination may encode: an `alpha_search`
/// operation whose value is a request, which a result is not. The destination decides whether it
/// serves the operation.
pub fn check_request(operation: &Document) -> Result<()> {
    let value = value(operation)?;
    if !boundary::is(operation, value, "phase", "request")? {
        return Err(Error::Schema);
    }
    object(operation, operation.required(value, "body")?)
}

/// Request egress for one destination, like every other protocol's: it encodes only what
/// that destination's own fence validated, so a client-only fence authorizes no upload.
pub struct Egress {
    pub destination: &'static str,
}

impl codec::RequestEgress for Egress {
    fn encode(&self, request: &codec::ValidatedRequest<'_>, output: &mut Writer) -> Result<ScratchLease> {
        let view = request.for_destination(self.destination)?;
        check_request(view.document)?;
        encode(output, view.document)
    }
}

/// Writes the native body an operation document carries.
pub fn encode(owner: &mut Writer, operation: &Document) -> Result<ScratchLease> {
    operation.check_owner(owner)?;
    let body = operation.required(value(operation)?, "body")?;
    object(operation, body)?;
    encode::scratch(owner, |e| operation.write(body, e))
}

fn value(operation: &Document) -> Result<usize> {
    let root = operation.root();
    if !boundary::is(operation, root, "kind", "alpha_search")? {
        return Err(Error::Unsupported);
    }
    operation.required(root, "value")
}

fn object(doc: &Document, node: usize) -> Result<()> {
    if matches!(doc.node(node)?.value, Value::Object) {
        Ok(())
    } else {
        Err(Error::Schema)
    }
}
