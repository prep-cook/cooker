// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/anthropic/egress.rs
use super::{is, object};
use ck_provider::codec::{
    Result,
    document::{Document, Value},
    encode::Encoder,
};

/// Writes `message_delta.usage` without the `Message.usage`-only members a snapshot merged in.
pub(super) fn write_delta_usage(doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
    const MESSAGE_ONLY: [&str; 5] = ["cache_creation", "service_tier", "inference_geo", "speed", "x_ck"];
    if let Some(native) = doc.member(doc.root(), "native")?
        && is(doc, native, "protocol", "anthropic")?
    {
        return object(doc, doc.required(native, "value")?, &MESSAGE_ONLY, e);
    }
    write_usage(doc, false, e)
}
/// Writes `usage` in Anthropic names; `complete` writes an unknown input or output count as 0.
pub(super) fn write_usage(doc: &Document, complete: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let root = doc.root();
    if let Some(native) = doc.member(root, "native")?
        && is(doc, native, "protocol", "anthropic")?
    {
        let value = doc.required(native, "value")?;
        // `x_ck` carries gateway counts Anthropic usage has no member for.
        return match doc.node(value)?.value {
            Value::Object => object(doc, value, &["x_ck"], e),
            _ => doc.write(value, e),
        };
    }
    e.bytes(b"{")?;
    let mut first = true;
    if doc.member(root, "input_uncached_tokens")?.is_none() {
        let uncached = derived_uncached(doc, root)?;
        if uncached.is_some() || complete {
            e.bytes(b"\"input_tokens\":")?;
            e.unsigned(uncached.unwrap_or(0))?;
            first = false;
        }
    }
    for (from, to) in [
        ("input_uncached_tokens", "input_tokens"),
        ("cache_read_tokens", "cache_read_input_tokens"),
        ("cache_write_tokens", "cache_creation_input_tokens"),
        ("output_tokens", "output_tokens"),
    ] {
        if let Some(value) = doc.member(root, from)? {
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            e.string(to)?;
            e.bytes(b":")?;
            doc.write(value, e)?;
        }
    }
    // A complete usage always wrote input_tokens first.
    if complete && doc.member(root, "output_tokens")?.is_none() {
        e.bytes(b",\"output_tokens\":0")?;
    }
    e.bytes(b"}")
}
/// Claude's uncached input, when inclusive input is known and consistent with the cache
/// components; an unreported cache component counts as 0.
fn derived_uncached(doc: &Document, root: usize) -> Result<Option<u64>> {
    let mut counts = [0; 3];
    for (count, key) in counts
        .iter_mut()
        .zip(["input_tokens", "cache_read_tokens", "cache_write_tokens"])
    {
        let Some(node) = doc.member(root, key)? else {
            if key == "input_tokens" {
                return Ok(None);
            }
            continue;
        };
        let Ok(value) = doc.unsigned(node) else {
            return Ok(None);
        };
        *count = value;
    }
    Ok(counts[1]
        .checked_add(counts[2])
        .and_then(|cached| counts[0].checked_sub(cached)))
}
