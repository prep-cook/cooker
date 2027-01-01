use crate::codec::{
    self, Capability, Error, Operation, RequestView, Result, ValidatedRequest,
    document::{Document, Value},
    encode,
};
use ck_stream::{ScratchLease, Writer};

mod foreign;
pub mod meta;
pub use meta::validate as validate_meta;
mod native;
pub use native::native;
mod reasoning;
pub mod validate;
pub mod write;

use validate::validate;

pub struct ResponsesCapability;
impl Capability for ResponsesCapability {
    fn destination(&self) -> &'static str {
        "responses"
    }
    fn validate(&self, request: RequestView<'_>) -> Result<()> {
        validate(request, "responses")
    }
}

/// Responses semantics for the Antigravity steps, the only destination that reads Antigravity's
/// encrypted reasoning (Settled 62).
pub struct AntigravityCapability;
impl Capability for AntigravityCapability {
    fn destination(&self) -> &'static str {
        ANTIGRAVITY
    }
    fn validate(&self, request: RequestView<'_>) -> Result<()> {
        validate(request, ANTIGRAVITY)
    }
}

/// [`AntigravityCapability`]'s destination key.
pub(crate) const ANTIGRAVITY: &str = "antigravity";

/// The member the Antigravity egress sets on a reasoning item a producer tag proves this
/// account's own: stored history `codec::provenance::admit` admitted (Settled 73). The egress
/// never writes a client's own member of this name.
pub const PROVEN: &str = "_ck_proven";

/// Canonical, snake_case and camelCase names refused by the xAI Responses transport.
/// Refused rather than dropped, so that translation cannot silently discard a constraint.
pub const XAI_REFUSED_CONTROLS: &[(&str, &str, &str)] = &[
    ("n", "candidate_count", "candidateCount"),
    ("seed", "seed", "seed"),
    ("stop", "stop_sequences", "stopSequences"),
    ("presence_penalty", "presence_penalty", "presencePenalty"),
    ("frequency_penalty", "frequency_penalty", "frequencyPenalty"),
    ("logit_bias", "logit_bias", "logitBias"),
    ("logprobs", "response_logprobs", "responseLogprobs"),
    ("response_format", "response_format", "responseFormat"),
    ("web_search_options", "web_search_options", "webSearchOptions"),
];

fn xai_control(doc: &Document, field: &str, node: usize) -> Result<()> {
    if matches!(doc.node(node)?.value, Value::Null) {
        return Ok(());
    }
    let refused = match field {
        "n" => doc.unsigned(node)? != 1,
        "logprobs" => !matches!(doc.node(node)?.value, Value::Bool(false)),
        "response_format" => super::is(doc, node, "type", "json_object")?,
        _ => true,
    };
    if refused { Err(Error::Unsupported) } else { Ok(()) }
}

/// xAI uses Responses for every generation; Chat-only constraints must fail the fence.
pub fn validate_xai(view: RequestView<'_>) -> Result<()> {
    let doc = view.document;
    let parents = [Some(doc.root()), foreign::gemini_config(doc)?];
    for &(canonical, snake, camel) in XAI_REFUSED_CONTROLS {
        for field in [canonical, snake, camel] {
            for parent in parents.into_iter().flatten() {
                if let Some(node) = doc.member(parent, field)? {
                    xai_control(doc, canonical, node)?;
                }
            }
        }
    }
    if let Some(x) = doc.member(doc.root(), "x_ck")?
        && let Some(original) = doc.member(x, "original")?
    {
        for entry in doc.children(original)? {
            if doc.origin(entry)? != Some((doc.root(), None)) {
                continue;
            }
            let Value::String(pointer) = doc.node(doc.required(entry, "pointer")?)?.value else {
                return Err(Error::Schema);
            };
            let name = doc.pointer_name(pointer)?;
            for &(canonical, snake, camel) in XAI_REFUSED_CONTROLS {
                if doc.name_is(name, canonical)? || doc.name_is(name, snake)? || doc.name_is(name, camel)? {
                    xai_control(doc, canonical, doc.required(entry, "value")?)?;
                }
            }
        }
    }
    // Count the same translated request that generation would send.
    validate(
        RequestView {
            operation: match view.operation {
                Operation::CountTokens => Operation::Generate,
                operation => operation,
            },
            ..view
        },
        "xai",
    )
}

/// Responses semantics with the isolated Codex request controls enabled.
pub struct CodexCapability;
impl Capability for CodexCapability {
    fn destination(&self) -> &'static str {
        "codex"
    }
    fn validate(&self, request: RequestView<'_>) -> Result<()> {
        validate(request, "codex")
    }
}

pub struct Egress {
    pub destination: &'static str,
    pub upstream_stream: bool,
}
impl Egress {
    pub(crate) fn encode_native(
        &self,
        request: &ValidatedRequest<'_>,
        owner: &mut Writer,
        start: usize,
    ) -> Result<(ScratchLease, Option<usize>)> {
        let mark = std::cell::Cell::new(None);
        let lease = self.encode_inner(request, owner, None, Some((start, &mark)))?;
        Ok((lease, mark.get()))
    }

    pub(crate) fn encode_for_model(
        &self,
        request: &ValidatedRequest<'_>,
        owner: &mut Writer,
        model: &str,
    ) -> Result<ScratchLease> {
        self.encode_inner(request, owner, Some(model), None)
    }

    fn encode_inner(
        &self,
        request: &ValidatedRequest<'_>,
        owner: &mut Writer,
        model: Option<&str>,
        delta: Option<(usize, &std::cell::Cell<Option<usize>>)>,
    ) -> Result<ScratchLease> {
        let view = request.for_destination(self.destination)?;
        view.document.check_owner(owner)?;
        if self.destination == "xai" {
            validate_xai(view)?;
        } else if self.destination == "meta" {
            meta::validate(view)?;
        } else {
            validate(view, self.destination)?;
        }
        if view.operation == Operation::Compact && self.upstream_stream {
            return Err(Error::Unsupported);
        }
        encode::scratch(owner, |e| {
            write::write_request_with_delta(view, self.upstream_stream, self.destination, model, e, delta)
        })
    }
}

impl codec::RequestEgress for Egress {
    fn encode(&self, request: &ValidatedRequest<'_>, owner: &mut Writer) -> Result<ScratchLease> {
        self.encode_inner(request, owner, None, None)
    }
}
