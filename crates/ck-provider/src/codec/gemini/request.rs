// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini/request.rs
use crate::codec::{
    self, Capability, Error, Operation, RequestView, Result, ValidatedRequest,
    document::{Document, Value},
    encode::{self, Encoder},
};
use ck_stream::{ScratchLease, Writer};

pub struct GeminiCapability;
impl Capability for GeminiCapability {
    fn destination(&self) -> &'static str {
        "gemini"
    }
    fn validate(&self, request: RequestView<'_>) -> Result<()> {
        super::request_schema::validate(request)
    }
}
pub struct Egress {
    pub destination: &'static str,
    pub upstream_stream: bool,
}
impl codec::RequestEgress for Egress {
    fn encode(&self, request: &ValidatedRequest<'_>, owner: &mut Writer) -> Result<ScratchLease> {
        let view = request.for_destination(self.destination)?;
        view.document.check_owner(owner)?;
        if view.operation == Operation::Compact || (view.operation == Operation::CountTokens && self.upstream_stream) {
            return Err(Error::Unsupported);
        }
        encode::scratch(owner, |e| super::request_encode::write(view, e))
    }
}
pub const CONFIG: &[(&str, &str)] = &[
    ("temperature", "temperature"),
    ("topP", "top_p"),
    ("maxOutputTokens", "max_tokens"),
    ("stopSequences", "stop"),
    ("candidateCount", "n"),
    ("seed", "seed"),
    ("responseModalities", "modalities"),
];
pub(super) fn config() -> &'static [(&'static str, &'static str)] {
    CONFIG
}
pub(super) fn originals(doc: &Document, parent: usize, carrier: Option<&str>, e: &mut Encoder<'_, '_>) -> Result<()> {
    for entry in doc.origins(parent)? {
        let (_, origin_carrier) = doc.origin(entry)?.ok_or(Error::Schema)?;
        // Another protocol's originals are its own fields, not Gemini's.
        if origin_carrier != carrier || !super::is(doc, entry, "protocol", "gemini")? {
            continue;
        }
        let pointer = doc.required(entry, "pointer")?;
        let Value::String(text) = doc.node(pointer)?.value else {
            return Err(Error::Schema);
        };
        let name = doc.pointer_name(text)?;
        let mut shadowed = false;
        for child in doc.children(parent)? {
            if let Some(current) = doc.node(child)?.name {
                if parent == doc.root() && doc.name_is(current, "x_ck")? {
                    continue;
                }
                shadowed |= doc.names_equal(name, current)?;
            }
        }
        if shadowed {
            continue;
        }
        e.bytes(b",")?;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        doc.write(doc.required(entry, "value")?, e)?;
    }
    Ok(())
}
