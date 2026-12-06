// Source: prep-cook/cooker 546ca49d crates/ck-server/src/observability/usage_record.rs (Detail::canonical and subset breakdown).
use ck_provider::usage_snapshot::{CanonicalUsage, Dimension, ResponseFacts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Quality {
    Complete,
    Inconsistent,
    Unclassified,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Breakdown {
    pub quality: Quality,
    pub total: u64,
    pub input: [u64; 4],
    pub output: [u64; 3],
    pub unclassified: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Detail {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cached: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub cache_creation_5m: Option<u64>,
    pub cache_creation_1h: Option<u64>,
    pub cache_creation_30m: Option<u64>,
    pub cache_creation_12h: Option<u64>,
    pub total: u64,
    pub breakdown: Breakdown,
    pub response_service_tier: String,
    pub unreported: Unreported,
    pub dimensions: Vec<(&'static str, Dimension)>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Unreported {
    pub input: bool,
    pub output: bool,
    pub reasoning: bool,
    pub cache_read: bool,
    pub cache_creation: bool,
    pub total: bool,
}

impl Detail {
    /// Canonical counts are inclusive. The total is the finalizer's resolved charge,
    /// or the independently reported total for a named telemetry scope.
    pub fn canonical(usage: &CanonicalUsage, facts: &ResponseFacts, total: Option<u64>) -> Self {
        let input = usage.input_tokens.unwrap_or(0);
        let output = usage.output_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_tokens.unwrap_or(0);
        let reasoning = usage.reasoning_tokens.unwrap_or(0);
        let breakdown = if let (Some(_), Some(_), Some(total)) = (usage.input_tokens, usage.output_tokens, total) {
            subset(input, cache_read, cache_write, output, reasoning, total)
        } else {
            Breakdown::unclassified(total.unwrap_or(0))
        };
        Self {
            input,
            output,
            reasoning,
            cached: cache_read,
            cache_read,
            cache_creation: cache_write,
            cache_creation_5m: usage.cache_write_5m_tokens,
            cache_creation_1h: usage.cache_write_1h_tokens,
            cache_creation_30m: usage.cache_write_30m_tokens,
            cache_creation_12h: usage.cache_write_12h_tokens,
            total: total.unwrap_or(0),
            breakdown,
            response_service_tier: facts
                .service_tier
                .clone()
                .or_else(|| usage.service_tier.clone())
                .unwrap_or_default(),
            unreported: Unreported {
                input: usage.input_tokens.is_none(),
                output: usage.output_tokens.is_none(),
                reasoning: usage.reasoning_tokens.is_none(),
                cache_read: usage.cache_read_tokens.is_none(),
                cache_creation: usage.cache_write_tokens.is_none(),
                total: total.is_none(),
            },
            dimensions: usage.dimensions.clone(),
        }
    }
}

impl Breakdown {
    fn unclassified(total: u64) -> Self {
        Self {
            quality: if total == 0 {
                Quality::Complete
            } else {
                Quality::Unclassified
            },
            total,
            input: [0; 4],
            output: [0; 3],
            unclassified: total,
        }
    }
}

impl Default for Breakdown {
    fn default() -> Self {
        Self::unclassified(0)
    }
}

fn subset(input: u64, cache_read: u64, cache_write: u64, output: u64, reasoning: u64, total: u64) -> Breakdown {
    let cache = cache_read.checked_add(cache_write);
    let Some(cache) = cache.filter(|c| input.checked_add(output) == Some(total) && *c <= input && reasoning <= output)
    else {
        // Unlike the legacy parser, zero is not a missing total here. Do not
        // invent a new sum when the already-resolved upstream total disagrees.
        return Breakdown {
            quality: Quality::Inconsistent,
            ..Breakdown::unclassified(total)
        };
    };
    Breakdown {
        quality: Quality::Complete,
        total,
        input: [input, input - cache, cache_read, cache_write],
        output: [output, output - reasoning, reasoning],
        unclassified: 0,
    }
}
