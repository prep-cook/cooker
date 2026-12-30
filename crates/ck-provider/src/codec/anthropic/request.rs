use crate::codec::{
    self, Capability, Error, Operation, RequestView, Result, ValidatedRequest, document::Value, encode,
};
use ck_stream::{ScratchLease, Writer};

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
#[path = "request_thinking.rs"]
pub(super) mod thinking;

#[derive(Clone, Default)]
pub struct AnthropicCapability {
    /// `max_tokens` for a generation request without one: the per-model setting, else the
    /// model's output maximum (owner ruling 2026-11-15). `None` refuses such a request with
    /// [`Error::MaxTokensRequired`].
    pub default_max_tokens: Option<u64>,
    /// Thinking support of the upstream model, not the client alias.
    pub budget: Budget,
    /// Whether the destination counts a tool result sent without its call.
    pub count_fragments: bool,
    /// Set only for requests that use the ordinary Claude Messages contract.
    pub sampling: Option<Sampling>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sampling {
    Unchanged,
    Exclusive,
    Unsupported,
}
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub enum Budget {
    /// No registry data: the official minimum of 1024 applies.
    #[default]
    Unknown,
    /// The model is known not to support thinking.
    Unsupported,
    Supported {
        support: std::sync::Arc<crate::registry::ThinkingSupport>,
        convert_native_effort: bool,
    },
    /// The executor adjusts budgets after encoding and uses model defaults for unknown levels.
    BestEffort(Option<std::sync::Arc<crate::registry::ThinkingSupport>>),
}
impl Capability for AnthropicCapability {
    fn destination(&self) -> &'static str {
        "anthropic"
    }
    fn anthropic_budget(&self) -> Budget {
        self.budget.clone()
    }
    fn anthropic_sampling(&self) -> Option<Sampling> {
        self.sampling
    }
    fn validate(&self, view: RequestView<'_>) -> Result<()> {
        super::request_schema::validate_for(view, self)?;
        if matches!(self.budget, Budget::BestEffort(_)) {
            return Ok(());
        }
        self.budget(view)
    }
}
impl AnthropicCapability {
    /// A native budget must meet the minimum unless the request converts it to effort.
    /// Interleaved thinking may allow budgets at or above `max_tokens`.
    fn budget(&self, view: RequestView<'_>) -> Result<()> {
        let (doc, root) = (view.document, view.document.root());
        let x = doc.required(root, "x_ck")?;
        if !super::is(doc, x, "original_protocol", "anthropic")? {
            return Ok(());
        }
        let Some(thinking) = doc.member(x, "thinking")? else {
            return Ok(());
        };
        let enabled = doc.member(thinking, "enabled")?.map(|n| doc.node(n)).transpose()?;
        let enabled = enabled.is_some_and(|n| matches!(n.value, Value::Bool(true)));
        let Some(budget) = doc.member(thinking, "budget_tokens")?.filter(|_| enabled) else {
            return Ok(());
        };
        let budget = doc.unsigned(budget)?;
        let min = match &self.budget {
            Budget::Supported { support, .. } if support.min > 0 || support.max > 0 => support.min.max(1024) as u64,
            Budget::Supported { support, .. } if support.dynamic_allowed || !support.levels.is_empty() => {
                return if self.sampling.is_some() {
                    Ok(())
                } else {
                    Err(Error::Unsupported)
                };
            }
            _ => 1024,
        };
        if budget < min {
            return Err(Error::Schema);
        }
        Ok(())
    }
}
pub struct Egress {
    pub destination: &'static str,
    pub upstream_stream: bool,
    /// The limit for a request without one; `None` leaves `max_tokens` out for the executor's
    /// payload rules to set (the fence admitted the request).
    pub default_max_tokens: Option<u64>,
}
impl Egress {
    /// Writes `,"max_tokens":` when a generation or compaction request has none: its
    /// `max_completion_tokens`, else the default, else nothing.
    pub(super) fn fill_max_tokens(&self, view: RequestView<'_>, e: &mut encode::Encoder<'_, '_>) -> Result<()> {
        let (doc, root) = (view.document, view.document.root());
        if view.operation == Operation::CountTokens || doc.member(root, "max_tokens")?.is_some() {
            return Ok(());
        }
        match (doc.member(root, "max_completion_tokens")?, self.default_max_tokens) {
            (Some(limit), _) => {
                e.bytes(b",\"max_tokens\":")?;
                doc.write(limit, e)
            }
            (None, Some(limit)) => {
                e.bytes(b",\"max_tokens\":")?;
                e.unsigned(limit)
            }
            (None, None) => Ok(()),
        }
    }
}
impl codec::RequestEgress for Egress {
    fn encode(&self, request: &ValidatedRequest<'_>, owner: &mut Writer) -> Result<ScratchLease> {
        let view = request.for_destination(self.destination)?;
        view.document.check_owner(owner)?;
        // Messages answers a compaction in one JSON body only.
        if view.operation != Operation::Generate && self.upstream_stream {
            return Err(Error::Unsupported);
        }
        let tools = super::request_tools::client_tools(view.document)?;
        encode::scratch(owner, |e| {
            super::request_encode::write(
                view,
                self,
                &request.anthropic_budget,
                request.anthropic_sampling,
                &tools,
                e,
            )
        })
    }
}
