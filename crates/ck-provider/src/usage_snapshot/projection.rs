use super::{DIMENSIONS, TIERS};
use crate::codec::{
    Result,
    json::string_is,
    source::{Source, Span},
};

/// Only accounting reads this projection. The native protocol can follow its value, so
/// keep paths used by any protocol and let the snapshot select the applicable rows.
pub(super) fn keep(source: &Source, parent: Option<Span>, key: Span) -> Result<bool> {
    let names: &[&str] = match parent {
        None => &["x_ck", "scope", "usage", "model", "service_tier"],
        Some(p) if string_is(source, p, "x_ck")? => &["v", "seq", "choice_index"],
        Some(p) if string_is(source, p, "usage")? => &[
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "input_uncached_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
            "cache_write_by_ttl",
            "reasoning_tokens",
            "final",
            "native",
        ],
        Some(p) if string_is(source, p, "cache_write_by_ttl")? => &["300", "3600", "1800", "43200"],
        Some(p) if string_is(source, p, "native")? => &["protocol", "value"],
        Some(p) if string_is(source, p, "value")? => {
            for &(_, tier) in TIERS {
                if string_is(source, key, tier)? {
                    return Ok(true);
                }
            }
            for &(_, path, _, _) in DIMENSIONS {
                if string_is(source, key, path[0])? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        Some(p) => {
            for &(_, path, _, _) in DIMENSIONS {
                if let [group, member] = path
                    && string_is(source, p, group)?
                    && string_is(source, key, member)?
                {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
    };
    for name in names {
        if string_is(source, key, name)? {
            return Ok(true);
        }
    }
    Ok(false)
}
