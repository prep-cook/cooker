// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/anthropic/request.rs
use crate::codec::{
    self, Capability, Error, Operation, RequestView, Result, ValidatedRequest, document::Value, encode,
};
use ck_stream::{ScratchLease, Writer};

#[derive(Clone, Copy, Default)]
pub struct AnthropicCapability {
    /// `max_tokens` for a generation request without one: the per-model setting, else the
    /// model's output maximum (owner ruling 2026-11-15). `None` refuses such a request with
    /// [`Error::MaxTokensRequired`].
    pub default_max_tokens: Option<u64>,
    /// What the model accepts as `thinking.budget_tokens`, from the registry `thinking` data.
    pub budget: Budget,
}
/// A model's manual thinking budget (`thinking.type: enabled`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Budget {
    /// No registry data: the official minimum of 1024 applies.
    #[default]
    Unknown,
    /// Manual thinking with a budget of at least `min`.
    Manual { min: u64 },
    /// Adaptive thinking only: the API refuses `type: enabled` and any budget.
    Adaptive,
}
impl Capability for AnthropicCapability {
    fn destination(&self) -> &'static str {
        "anthropic"
    }
    fn validate(&self, view: RequestView<'_>) -> Result<()> {
        super::request_schema::validate(view, self.default_max_tokens)?;
        self.budget(view)
    }
}
impl AnthropicCapability {
    /// Refuses a thinking budget below the minimum or sent to an adaptive-only model; nothing
    /// is adjusted. A budget of at least `max_tokens` passes: interleaved thinking, a header
    /// the fence does not see, allows it, so the official API judges.
    fn budget(&self, view: RequestView<'_>) -> Result<()> {
        let (doc, root) = (view.document, view.document.root());
        let Some(thinking) = doc.member(doc.required(root, "x_ck")?, "thinking")? else {
            return Ok(());
        };
        let enabled = doc.member(thinking, "enabled")?.map(|n| doc.node(n)).transpose()?;
        let enabled = enabled.is_some_and(|n| matches!(n.value, Value::Bool(true)));
        let Some(budget) = doc.member(thinking, "budget_tokens")?.filter(|_| enabled) else {
            return Ok(());
        };
        let budget = doc.unsigned(budget)?;
        let min = match self.budget {
            Budget::Unknown => 1024,
            Budget::Manual { min } => min.max(1024),
            Budget::Adaptive => return Err(Error::Unsupported),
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
        encode::scratch(owner, |e| super::request_encode::write(view, self, e))
    }
}
