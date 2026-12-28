//! Usage snapshots: partial native usage merges into the retained snapshot it updates.

use super::State;
use crate::codec::{
    Error, Result,
    chat::request::strings::name_text,
    document::{Document, Value},
    encode::Encoder,
    event::{Emitter, Kind, Scope},
};
use ck_stream::Writer;
use std::collections::HashSet;

/// The most a merged usage snapshot may hold, in bytes. Every later usage event publishes it
/// again, so a large one would multiply a stream many times over. The counts and per-modality
/// details Gemini reports take a small fraction of this.
const MAX_USAGE_BYTES: u64 = 16 * 1024;

impl State {
    /// Merges a partial `usageMetadata` into the retained snapshot: supplied members replace
    /// their old values. An explicit total holds until a count changes; the cached count is part of
    /// the prompt's and leaves the total.
    pub(super) fn usage(&mut self, owner: &mut Writer, doc: &Document, usage: usize) -> Result<()> {
        super::super::object(doc, usage)?;
        let mut next = super::super::mapped(owner, |e| doc.write(usage, e))?;
        if let Some(previous) = self.usage.take() {
            let old = next.absorb(previous)?;
            let mut supplied = HashSet::new();
            let (mut recounted, mut unknown) = (false, false);
            for current in next.children(next.root())? {
                let name = name_text(&next, next.node(current)?.name.ok_or(Error::Schema)?)?;
                if matches!(
                    name.as_str(),
                    "promptTokenCount" | "candidatesTokenCount" | "thoughtsTokenCount" | "toolUsePromptTokenCount"
                ) {
                    let count = next.unsigned(current).ok();
                    let before = next.member(old, &name)?.and_then(|n| next.unsigned(n).ok());
                    recounted |= count != before;
                    unknown |= count.is_none();
                }
                supplied.insert(name);
            }
            // With a count withdrawn, the old total is still the best that is known.
            if recounted && !unknown {
                supplied.insert("totalTokenCount".into());
            }
            let mut field = next.node(old)?.first;
            while let Some(n) = field {
                field = next.node(n)?.next;
                let name = next.node(n)?.name.ok_or(Error::Schema)?;
                if !supplied.contains(&name_text(&next, name)?) {
                    next.detach(old, n)?;
                    next.append(next.root(), n)?;
                }
            }
        }
        // A fresh copy drops the absorbed snapshot's detached nodes and backing.
        let merged = super::super::mapped(owner, |e| next.write(next.root(), e))?;
        if merged.input().len() > MAX_USAGE_BYTES {
            return Err(Error::Limit);
        }
        emit(&mut self.emitter, owner, &merged, false)?;
        self.usage = Some(merged);
        Ok(())
    }
}
pub(super) fn emit(emitter: &mut Emitter, owner: &mut Writer, doc: &Document, final_snapshot: bool) -> Result<()> {
    let root = doc.root();
    for key in [
        "promptTokenCount",
        "candidatesTokenCount",
        "thoughtsTokenCount",
        "totalTokenCount",
        "cachedContentTokenCount",
    ] {
        if let Some(n) = doc.member(root, key)?
            && !matches!(doc.node(n)?.value, Value::Null)
        {
            doc.unsigned(n)?;
        }
    }
    emitter.emit(
        owner,
        Kind::Usage,
        Scope::default(),
        |e| {
            e.bytes(b",\"usage\":{\"final\":")?;
            e.bytes(if final_snapshot { b"true" } else { b"false" })?;
            for (wire, canonical) in [
                ("totalTokenCount", "total_tokens"),
                ("cachedContentTokenCount", "cache_read_tokens"),
                ("thoughtsTokenCount", "reasoning_tokens"),
            ] {
                if let Some(n) = doc.member(root, wire)?
                    && !matches!(doc.node(n)?.value, Value::Null)
                {
                    e.bytes(b",")?;
                    e.string(canonical)?;
                    e.bytes(b":")?;
                    doc.write(n, e)?;
                }
            }
            let input = sum(
                doc,
                root,
                "promptTokenCount",
                "toolUsePromptTokenCount",
                "input_tokens",
                e,
            )?;
            let output = sum(
                doc,
                root,
                "candidatesTokenCount",
                "thoughtsTokenCount",
                "output_tokens",
                e,
            )?;
            derived(&[input, output], e)?;
            modalities(doc, root, e)?;
            e.bytes(b",\"native\":{\"protocol\":\"gemini\",\"value\":")?;
            doc.write(root, e)?;
            e.bytes(b"}}")
        },
        |_| Ok(()),
    )?;
    Ok(())
}

/// A count the snapshot reports: present and not null.
fn known(doc: &Document, parent: usize, key: &str) -> Result<Option<u64>> {
    match doc.member(parent, key)? {
        Some(n) if !matches!(doc.node(n)?.value, Value::Null) => Ok(Some(doc.unsigned(n)?)),
        _ => Ok(None),
    }
}

/// Writes `canonical` as the reported `base` plus `addend`: Gemini counts tool-use prompt tokens
/// apart from the prompt and thoughts apart from the candidates, and bills both. Either may be
/// omitted; an addend that is null or not an unsigned integer leaves the sum unknown rather than
/// failing the snapshot. Returns the name when the sum added a reported addend, so it is derived.
fn sum(
    doc: &Document,
    root: usize,
    base: &str,
    addend: &str,
    canonical: &'static str,
    e: &mut Encoder<'_, '_>,
) -> Result<Option<&'static str>> {
    let base = known(doc, root, base)?;
    let (total, derived) = match (base, doc.member(root, addend)?) {
        (None, None) => return Ok(None),
        (Some(base), None) => (base, None),
        (base, Some(node)) => match doc.unsigned(node) {
            Ok(addend) => (
                base.unwrap_or(0).checked_add(addend).ok_or(Error::Schema)?,
                Some(canonical),
            ),
            Err(Error::Schema) => return Ok(None),
            Err(error) => return Err(error),
        },
    };
    e.bytes(b",")?;
    e.string(canonical)?;
    e.bytes(b":")?;
    e.unsigned(total)?;
    Ok(derived)
}

fn derived(names: &[Option<&str>], e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for name in names.iter().flatten() {
        e.bytes(if first { b",\"derived\":[" } else { b"," })?;
        first = false;
        e.string(name)?;
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(())
}

/// Audio counts from the per-modality breakdowns, and text and image counts as details. Other
/// modalities (video, document) and the cache and tool-use breakdowns stay in `native`.
fn modalities(doc: &Document, root: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    // Top-level counts come first: the details object closes the run.
    const MAP: [(&str, &str, &str, bool); 6] = [
        ("promptTokensDetails", "AUDIO", "input_audio_tokens", false),
        ("candidatesTokensDetails", "AUDIO", "output_audio_tokens", false),
        ("promptTokensDetails", "TEXT", "input_text_tokens", true),
        ("promptTokensDetails", "IMAGE", "input_image_tokens", true),
        ("candidatesTokensDetails", "TEXT", "output_text_tokens", true),
        ("candidatesTokensDetails", "IMAGE", "output_image_tokens", true),
    ];
    let mut details = false;
    for (list, modality, canonical, detail) in MAP {
        let Some(count) = modality_count(doc, root, list, modality)? else {
            continue;
        };
        e.bytes(if detail && !details { b",\"details\":{" } else { b"," })?;
        details |= detail;
        e.string(canonical)?;
        e.bytes(b":")?;
        e.unsigned(count)?;
    }
    if details {
        e.bytes(b"}")?;
    }
    Ok(())
}

/// The reported `tokenCount` of one modality in a `ModalityTokenCount` list.
fn modality_count(doc: &Document, root: usize, list: &str, modality: &str) -> Result<Option<u64>> {
    let Some(list) = doc.member(root, list)? else {
        return Ok(None);
    };
    if matches!(doc.node(list)?.value, Value::Null) {
        return Ok(None);
    }
    super::super::array(doc, list)?;
    for entry in doc.children(list)? {
        super::super::object(doc, entry)?;
        if let Some(name) = doc.member(entry, "modality")?
            && doc.string_is(name, modality)?
        {
            return known(doc, entry, "tokenCount");
        }
    }
    Ok(None)
}
