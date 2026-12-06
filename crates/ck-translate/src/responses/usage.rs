// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/usage.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::responses::usage`)
pub(crate) use ck_provider::codec::responses::usage::*;
use ck_provider::codec::{
    Result,
    document::{Document, Value},
};

fn overlay_ttl(doc: &mut Document, usage: usize, value: usize) -> Result<()> {
    let object = |doc: &Document, n: usize| matches!(doc.node(n).map(|n| n.value), Ok(Value::Object));
    let buckets = doc.member(usage, "cache_write_by_ttl")?.filter(|&n| object(doc, n));
    for (field, seconds) in TTL {
        let canonical = match buckets {
            Some(buckets) => doc
                .member(buckets, seconds)?
                .filter(|&n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))),
            None => None,
        };
        let details = doc.member(value, "input_tokens_details")?.filter(|&n| object(doc, n));
        let parent = match details {
            Some(d) => doc.member(d, "cache_write_tokens_details")?.filter(|&n| object(doc, n)),
            None => None,
        };
        match (canonical, parent) {
            (Some(count), parent) => {
                let parent = match (parent, details) {
                    (Some(p), _) => p,
                    (None, Some(d)) => doc.set(d, "cache_write_tokens_details", Value::Object)?,
                    (None, None) => {
                        let d = doc.set(value, "input_tokens_details", Value::Object)?;
                        doc.set(d, "cache_write_tokens_details", Value::Object)?
                    }
                };
                let target = doc.set(parent, field, Value::Null)?;
                doc.transplant(target, count)?;
            }
            (None, Some(parent)) => {
                if ttl_count(doc, parent, field)?.is_some() {
                    doc.remove(parent, field)?;
                }
            }
            (None, None) => {}
        }
    }
    Ok(())
}

pub(super) fn project(doc: &mut Document, usage: usize) -> Result<usize> {
    if let Some(native) = doc.member(usage, "native")?
        && super::is(doc, native, "protocol", "responses")?
    {
        let value = doc.required(native, "value")?;
        overlay(doc, usage, value)?;
        if matches!(doc.node(value)?.value, Value::Object) {
            cache_details(doc, value)?;
        }
        return Ok(value);
    }
    let result = doc.add(None, Value::Object)?;
    for name in ["input_tokens", "output_tokens", "total_tokens", "input_uncached_tokens"] {
        super::move_field(doc, usage, name, result, name)?;
    }
    for (name, fields) in [
        (
            "input_tokens_details",
            &[
                ("cache_read_tokens", "cached_tokens"),
                ("input_audio_tokens", "audio_tokens"),
                ("cache_write_tokens", "cache_write_tokens"),
            ][..],
        ),
        (
            "output_tokens_details",
            &[
                ("reasoning_tokens", "reasoning_tokens"),
                ("output_audio_tokens", "audio_tokens"),
            ][..],
        ),
    ] {
        let mut details = None;
        for &(from, to) in fields {
            if doc.member(usage, from)?.is_some() {
                let target = match details {
                    Some(target) => target,
                    None => *details.insert(doc.set(result, name, Value::Object)?),
                };
                super::move_field(doc, usage, from, target, to)?;
            }
        }
    }
    cache_details(doc, result)?;
    Ok(result)
}

fn cache_details(doc: &mut Document, usage: usize) -> Result<()> {
    let details = match doc
        .member(usage, "input_tokens_details")?
        .filter(|&d| matches!(doc.node(d).map(|n| n.value), Ok(Value::Object)))
    {
        Some(details) => details,
        None => doc.set(usage, "input_tokens_details", Value::Object)?,
    };
    if let Some(write) = doc.remove(usage, "cache_write_tokens")?
        && !matches!(doc.node(write)?.value, Value::Null)
    {
        doc.remove(details, "cache_write_tokens")?;
        doc.append(details, write)?;
    }
    for name in ["cached_tokens", "cache_write_tokens"] {
        if doc
            .member(details, name)?
            .is_none_or(|n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Null)))
        {
            doc.set(details, name, Value::Unsigned(0))?;
        }
    }
    Ok(())
}

const NATIVE_COUNTS: &[(&str, Option<&str>, &str)] = &[
    ("input_tokens", None, "input_tokens"),
    ("output_tokens", None, "output_tokens"),
    ("total_tokens", None, "total_tokens"),
    ("input_uncached_tokens", None, "input_uncached_tokens"),
    ("cache_read_tokens", Some("input_tokens_details"), "cached_tokens"),
    ("input_audio_tokens", Some("input_tokens_details"), "audio_tokens"),
    ("reasoning_tokens", Some("output_tokens_details"), "reasoning_tokens"),
    ("output_audio_tokens", Some("output_tokens_details"), "audio_tokens"),
];

fn overlay(doc: &mut Document, usage: usize, value: usize) -> Result<()> {
    if !matches!(doc.node(value)?.value, Value::Object) {
        return Ok(());
    }
    let nested_write = doc.member(value, "cache_write_tokens")?.is_none()
        && doc
            .member(value, "input_tokens_details")?
            .map(|d| doc.member(d, "cache_write_tokens"))
            .transpose()?
            .flatten()
            .is_some();
    let write = (
        "cache_write_tokens",
        nested_write.then_some("input_tokens_details"),
        "cache_write_tokens",
    );
    for &(name, details, field) in NATIVE_COUNTS.iter().chain([&write]) {
        let mut derived = false;
        if let Some(list) = doc.member(usage, "derived")? {
            for entry in doc.children(list)? {
                derived |= doc.string_is(entry, name)?;
            }
        }
        let parent = match details {
            Some(d) => doc
                .member(value, d)?
                .filter(|&p| matches!(doc.node(p).map(|n| n.value), Ok(Value::Object))),
            None => Some(value),
        };
        let canonical = doc
            .member(usage, name)?
            .filter(|&c| !matches!(doc.node(c).map(|n| n.value), Ok(Value::Null)));
        match canonical {
            _ if derived => {}
            Some(count) => {
                let parent = match (parent, details) {
                    (Some(p), _) => p,
                    (None, Some(d)) => doc.set(value, d, Value::Object)?,
                    (None, None) => return Err(ck_provider::codec::Error::Schema),
                };
                let target = doc.set(parent, field, Value::Null)?;
                doc.transplant(target, count)?;
            }
            None => {
                if let Some(p) = parent
                    && let Some(n) = doc.member(p, field)?
                    && !matches!(doc.node(n)?.value, Value::Null)
                {
                    doc.remove(p, field)?;
                }
            }
        }
    }
    overlay_ttl(doc, usage, value)
}
