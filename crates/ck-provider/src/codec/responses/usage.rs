use crate::codec::{
    Result,
    document::{Document, Value},
    encode::Encoder,
    event::{Emitter, Kind, Scope},
};
use ck_stream::Writer;

#[derive(Default)]
pub(super) struct Usage {
    native: Option<Document>,
}
impl Usage {
    pub fn update(&mut self, owner: &mut Writer, doc: &Document, node: usize) -> Result<()> {
        let incoming = super::mapped(owner, |e| doc.write(node, e))?;
        if let Some(current) = &mut self.native {
            let index = current.absorb(incoming)?;
            current.merge(current.root(), index)?;
        } else {
            self.native = Some(incoming);
        }
        Ok(())
    }
    pub fn seen(&self) -> bool {
        self.native.is_some()
    }
    pub fn emit(&self, owner: &mut Writer, emitter: &mut Emitter, final_snapshot: bool) -> Result<()> {
        if self.seen() {
            emitter.emit(
                owner,
                Kind::Usage,
                Scope::default(),
                |e| {
                    e.bytes(b",\"usage\":")?;
                    self.write(e, final_snapshot)
                },
                |_| Ok(()),
            )?;
        }
        Ok(())
    }
    fn write(&self, e: &mut Encoder<'_, '_>, final_snapshot: bool) -> Result<()> {
        let doc = self.native.as_ref().ok_or(crate::codec::Error::Schema)?;
        let root = doc.root();
        e.bytes(b"{\"native\":{\"protocol\":\"responses\",\"value\":")?;
        doc.write(root, e)?;
        e.bytes(b"},\"final\":")?;
        e.bytes(if final_snapshot { b"true" } else { b"false" })?;
        if matches!(doc.node(root)?.value, Value::Object) {
            for name in [
                "input_tokens",
                "output_tokens",
                "total_tokens",
                "cache_write_tokens",
                "input_uncached_tokens",
            ] {
                if let Some(n) = doc.member(root, name)?
                    && !matches!(doc.node(n)?.value, Value::Null)
                {
                    doc.unsigned(n)?;
                    e.bytes(b",")?;
                    e.string(name)?;
                    e.bytes(b":")?;
                    doc.write(n, e)?;
                }
            }
            if doc.member(root, "total_tokens")?.is_none()
                && let (Some(a), Some(b)) = (doc.member(root, "input_tokens")?, doc.member(root, "output_tokens")?)
                && !matches!(doc.node(a)?.value, Value::Null)
                && !matches!(doc.node(b)?.value, Value::Null)
            {
                let total = doc
                    .unsigned(a)?
                    .checked_add(doc.unsigned(b)?)
                    .ok_or(crate::codec::Error::Schema)?;
                e.bytes(b",\"total_tokens\":")?;
                e.unsigned(total)?;
                e.bytes(b",\"derived\":[\"total_tokens\"]")?;
            }
            write_details(doc, root, e)?;
            if !write_ttl(doc, root, e)?
                && let Some(ttl) = doc.member(root, "cache_write_by_ttl")?
            {
                e.bytes(b",\"cache_write_by_ttl\":")?;
                doc.write(ttl, e)?;
            }
        }
        e.bytes(b"}")
    }
}

/// Writes the counts nested in the native token details under their canonical names; a
/// native top-level `cache_write_tokens` wins over the nested one.
fn write_details(doc: &Document, root: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    for (details, fields) in [
        (
            "input_tokens_details",
            &[
                ("cached_tokens", "cache_read_tokens"),
                ("audio_tokens", "input_audio_tokens"),
                ("cache_write_tokens", "cache_write_tokens"),
            ][..],
        ),
        (
            "output_tokens_details",
            &[
                ("reasoning_tokens", "reasoning_tokens"),
                ("audio_tokens", "output_audio_tokens"),
            ][..],
        ),
    ] {
        if let Some(details) = doc.member(root, details)?
            && matches!(doc.node(details)?.value, Value::Object)
        {
            for (from, to) in fields {
                if let Some(n) = doc.member(details, from)?
                    && !matches!(doc.node(n)?.value, Value::Null)
                    && (to != &"cache_write_tokens"
                        || doc
                            .member(root, to)?
                            .is_none_or(|n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))))
                {
                    doc.unsigned(n)?;
                    e.bytes(b",")?;
                    e.string(to)?;
                    e.bytes(b":")?;
                    doc.write(n, e)?;
                }
            }
        }
    }
    Ok(())
}

/// Writes OpenAI's cache-write TTL counts (`input_tokens_details.cache_write_tokens_details`) as
/// canonical buckets keyed by their duration in seconds; a null or omitted count, or one that is
/// not an unsigned integer, stays absent. Returns whether the source reported the details object.
fn write_ttl(doc: &Document, root: usize, e: &mut Encoder<'_, '_>) -> Result<bool> {
    let Some(details) = doc
        .member(root, "input_tokens_details")?
        .filter(|&d| matches!(doc.node(d).map(|n| n.value), Ok(Value::Object)))
        .map(|d| doc.member(d, "cache_write_tokens_details"))
        .transpose()?
        .flatten()
        .filter(|&d| matches!(doc.node(d).map(|n| n.value), Ok(Value::Object)))
    else {
        return Ok(false);
    };
    let mut first = true;
    for (native, seconds) in TTL {
        if let Some(count) = ttl_count(doc, details, native)? {
            e.bytes(if first { b",\"cache_write_by_ttl\":{" } else { b"," })?;
            first = false;
            e.string(seconds)?;
            e.bytes(b":")?;
            e.unsigned(count)?;
        }
    }
    if !first {
        e.bytes(b"}")?;
    }
    Ok(true)
}

/// OpenAI's cache-write TTL members and the canonical bucket each one maps to.
pub const TTL: [(&str, &str); 2] = [("ttl_30m_tokens", "1800"), ("ttl_12h_tokens", "43200")];

/// The TTL count `name` of `details` when it is an unsigned integer.
pub fn ttl_count(doc: &Document, details: usize, name: &str) -> Result<Option<u64>> {
    match doc.member(details, name)? {
        Some(n) => match doc.unsigned(n) {
            Ok(count) => Ok(Some(count)),
            Err(crate::codec::Error::Schema) => Ok(None),
            Err(error) => Err(error),
        },
        None => Ok(None),
    }
}
