//! Gemini generation and count boundaries over the canonical inference stream.

pub mod grounding;
pub mod request;
pub mod request_content;
mod request_encode;
mod request_foreign;
pub mod request_schema;
pub(in crate::codec) mod request_search;

pub mod response;

pub(in crate::codec) use request_encode::modalities;
pub(in crate::codec) use request_foreign::reasoning_signature;

use crate::boundary::{is, mapped, member, string};
use crate::codec::table::Table;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};

/// Writes `,"key":value` for every member of `parent` not named in `skip`.
fn members(doc: &Document, parent: usize, skip: &[&str], e: &mut Encoder<'_, '_>) -> Result<()> {
    for n in doc.children(parent)? {
        let name = doc.node(n)?.name.ok_or(Error::Schema)?;
        if skip
            .iter()
            .try_fold(false, |yes, key| Ok::<_, Error>(yes || doc.name_is(name, key)?))?
        {
            continue;
        }
        e.bytes(b",")?;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        doc.write(n, e)?;
    }
    Ok(())
}
/// Writes the Gemini source marker and `original` entries for the unknown members of each
/// `(parent, pointer prefix, known names)` group.
fn provenance(doc: &Document, groups: &[(usize, &str, &[&str])], e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"source\":{\"protocol\":\"gemini\"}")?;
    crate::boundary::original(doc, "gemini", groups, e)
}
pub fn object(doc: &Document, node: usize) -> Result<()> {
    if matches!(doc.node(node)?.value, Value::Object) {
        Ok(())
    } else {
        Err(Error::Schema)
    }
}
pub fn array(doc: &Document, node: usize) -> Result<()> {
    if matches!(doc.node(node)?.value, Value::Array) {
        Ok(())
    } else {
        Err(Error::Schema)
    }
}

pub fn origin(doc: &Document, parent: usize, carrier: &'static str) -> Result<Option<usize>> {
    for entry in doc.origins(parent)? {
        if doc.origin(entry)?.is_some_and(|(_, kind)| kind == Some(carrier)) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}
/// A supplied signature stays on its part. Only the first call of a turn can use the placeholder.
pub(in crate::codec) enum ReplaySignature {
    Supplied(usize),
    Placeholder,
}

impl ReplaySignature {
    pub(in crate::codec) fn write(self, doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
        match self {
            Self::Supplied(signature) => doc.write(signature, e),
            Self::Placeholder => e.string(crate::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR),
        }
    }
}

pub(in crate::codec) fn replay_signature(
    doc: &Document,
    part: usize,
    replayed: Option<usize>,
    fill_missing: bool,
) -> Result<Option<ReplaySignature>> {
    let bound = origin(doc, part, "signature")?
        .map(|entry| doc.required(entry, "signature"))
        .transpose()?;
    Ok(bound
        .or(replayed)
        .map(ReplaySignature::Supplied)
        .or(fill_missing.then_some(ReplaySignature::Placeholder)))
}

/// Whether two string nodes, possibly of different documents, hold the same characters.
pub fn same(a: &Document, x: usize, b: &Document, y: usize) -> Result<bool> {
    let (mut left, mut right) = (a.chars(x)?, b.chars(y)?);
    loop {
        let c = left.next_scalar()?;
        if c != right.next_scalar()? {
            return Ok(false);
        }
        if c.is_none() {
            return Ok(true);
        }
    }
}
