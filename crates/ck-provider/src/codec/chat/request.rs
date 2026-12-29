// Upstream encoding and capability; the client-side `Ingress` is in ck-translate `chat::request`.
use crate::codec::{
    self, Capability, Error, Operation, RequestView, Result, ValidatedRequest,
    document::{Document, Value},
    encode::{self, Encoder},
};
use ck_stream::{ScratchLease, Writer};

#[path = "request_index.rs"]
pub(crate) mod index;

#[path = "request_records.rs"]
mod records;
pub use records::read_request;

#[path = "request_glm.rs"]
mod glm;
pub use glm::GlmCapability;

#[path = "request_gemini.rs"]
pub mod gemini;
#[path = "request_json_schema.rs"]
pub mod json_schema;
#[path = "request_tools.rs"]
pub mod tools;
#[path = "request_turns.rs"]
pub(super) mod turns;
#[path = "request_write.rs"]
mod write;
use write::write_request;

#[path = "request_messages.rs"]
pub mod messages;
#[cfg(test)]
#[path = "request_scale_tests.rs"]
pub(crate) mod scale_tests;
#[path = "request_strings.rs"]
pub(crate) mod strings;

pub struct Egress {
    pub destination: &'static str,
    pub upstream_stream: bool,
}
impl codec::RequestEgress for Egress {
    fn encode(&self, request: &ValidatedRequest<'_>, owner: &mut Writer) -> Result<ScratchLease> {
        let view = request.for_destination(self.destination)?;
        if view.operation != Operation::Generate {
            return Err(Error::Unsupported);
        }
        view.document.check_owner(owner)?;
        let tools = tools::Tools::of(view.document)?;
        encode::scratch(owner, |e| write_request(view, &tools, self.upstream_stream, e))
    }
}

/// Chat's protocol capabilities; model-specific restrictions belong in a distinct policy key.
pub struct ChatCapability;
impl Capability for ChatCapability {
    fn destination(&self) -> &'static str {
        "chat"
    }
    fn validate(&self, view: RequestView<'_>) -> Result<()> {
        if view.operation != Operation::Generate {
            return Err(Error::Unsupported);
        }
        // Capability first: another protocol's valid request that Chat cannot carry, such as
        // Responses encrypted reasoning, is unsupported rather than malformed Chat.
        super::request_controls::destination(view.document)?;
        // Chat takes `top_logprobs` only beside `logprobs: true`. Nothing translates returned
        // log probabilities back to another protocol, so none is supplied for it.
        let (doc, root) = (view.document, view.document.root());
        if let Some(n) = doc.member(root, "top_logprobs")?
            && !matches!(doc.node(n)?.value, Value::Null)
            && !doc
                .member(root, "logprobs")?
                .is_some_and(|l| matches!(doc.node(l).map(|l| l.value), Ok(Value::Bool(true))))
        {
            return Err(Error::Unsupported);
        }
        messages::validate(view.document)?;
        tools::Tools::of(view.document)?.check(view.document)?;
        super::request_schema::validate(view.document, view.media)
    }
}

pub fn require_string(doc: &Document, node: usize) -> Result<()> {
    if matches!(
        doc.node(node)?.value,
        Value::String(_) | Value::Text(_) | Value::Id(_) | Value::Utf8Media
    ) {
        Ok(())
    } else {
        Err(Error::Schema)
    }
}
pub fn require_array(doc: &Document, node: usize) -> Result<()> {
    if matches!(doc.node(node)?.value, Value::Array) {
        Ok(())
    } else {
        Err(Error::Schema)
    }
}
