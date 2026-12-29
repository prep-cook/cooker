//! Per-attempt admission of tagged opaque items. Refusing another account's compaction item
//! follows an owner ruling; dropping its reasoning for that attempt follows Settled 73.
//!
//! History projection tags every opaque provider member of a stored response, such as a thinking
//! signature, encrypted reasoning or a compaction item, with the upstream account that produced
//! it. Only that account can read such a member. Before every attempt the server asks [`admit`]
//! what the candidate may receive:
//! - a compaction item from another producer refuses the candidate, which is skipped;
//! - reasoning or a signature from another producer is removed by [`drop_foreign`], and the
//!   conversation goes on without it;
//! - an untagged member, such as one a client replayed in full input, is left to the
//!   destination's fence, which admits only its own format.
//!
//! A tag is trusted because only the server writes one: client ingress builds `x_ck` itself and
//! never copies a client's `producer`. The owner cut the signed envelope (2026-11-15), so a
//! member a client replays from an earlier response carries no tag.
use super::bound_lists;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    table::Table,
};
use ck_stream::Writer;

/// The upstream account that produced a stored response: the credential's provider and auth
/// index. A replay entry carries it as `producer: {provider, credential}`; a compaction item's
/// entry also carries `compaction: true`, whatever protocol produced it.
#[derive(Clone, Copy, Debug)]
pub struct Producer<'a> {
    pub provider: &'a str,
    pub credential: &'a str,
}

/// What one candidate may receive of a request's tagged opaque items.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    /// Every tagged item is the candidate's own, or there is none.
    Keep,
    /// Reasoning or signatures from another producer: send the document [`drop_foreign`] leaves.
    Drop,
    /// A compaction item from another producer: the candidate cannot read it.
    Refuse,
}

/// Decides what the candidate whose account is `producer` may receive of `doc`.
pub fn admit(doc: &Document, producer: Producer<'_>) -> Result<Admission> {
    let Some(replay) = replay(doc)? else {
        return Ok(Admission::Keep);
    };
    let mut admission = Admission::Keep;
    for entry in doc.children(replay)? {
        let Some(tag) = doc.member(entry, "producer")? else {
            continue;
        };
        if own(doc, tag, producer)? {
            continue;
        }
        if compaction(doc, entry)? {
            return Ok(Admission::Refuse);
        }
        admission = Admission::Drop;
    }
    Ok(admission)
}

/// Removes every member another producer tagged and what it signs: a reasoning or redacted part,
/// or a message's reasoning parts. A signature riding on readable content, such as a Gemini text
/// or call part, leaves that content unless it is an empty text. A message left with nothing goes too.
pub fn drop_foreign(owner: &mut Writer, doc: &mut Document, producer: Producer<'_>) -> Result<()> {
    let Some(replay) = replay(doc)? else {
        return Ok(());
    };
    let mut foreign = Table::new(owner)?;
    let mut targets = Table::new(owner)?;
    for (index, entry) in doc.children(replay)?.enumerate() {
        if let Some(tag) = doc.member(entry, "producer")?
            && !own(doc, tag, producer)?
        {
            if compaction(doc, entry)? {
                return Err(Error::Unsupported);
            }
            foreign.push(index)?;
            if let Some((node, carrier)) = doc.origin(entry)? {
                targets.push((node, carrier.is_some()))?;
            }
        }
    }
    // Walk the live messages, not the parent links of possibly displaced nodes.
    if !targets.is_empty() {
        targets.sort_unstable();
        let messages = doc.required(doc.root(), "messages")?;
        doc.retain_children(messages, |doc, message| withdraw(doc, message, &targets))?;
    }
    drop(targets);
    prune(owner, doc, |index| foreign.binary_search(&index).is_ok())
}

/// A message-bound entry signs all its reasoning. A carried signature leaves readable text
/// and calls in place. Only a message affected by withdrawal can become vacant.
fn withdraw(doc: &mut Document, message: usize, targets: &[(usize, bool)]) -> Result<bool> {
    // Direct bindings sort before carried signatures on the same node.
    let binding = |node| {
        targets
            .get(targets.partition_point(|&(id, _)| id < node))
            .filter(|&&(id, _)| id == node)
            .map(|&(_, carried)| carried)
    };
    let whole = binding(message).is_some();
    let mut affected = whole;
    let mut occupied = false;
    for key in ["content", "tool_calls"] {
        let Some(list) = doc.member(message, key)? else {
            continue;
        };
        if !matches!(doc.node(list)?.value, Value::Array) {
            occupied = true;
            continue;
        }
        doc.retain_children(list, |doc, part| {
            let signed = match binding(part) {
                Some(false) => true,
                Some(true) => {
                    is(doc, part, "reasoning")?
                        || match doc.member(part, "text")? {
                            Some(text) => doc.string_is(text, "")?,
                            None => false,
                        }
                }
                None => false,
            };
            let remove = signed
                || (whole
                    && key == "content"
                    && (is(doc, part, "reasoning")?
                        || is(doc, part, "reasoning_summary")?
                        || is(doc, part, "encrypted")?));
            affected |= remove;
            Ok(!remove)
        })?;
        occupied |= doc.node(list)?.first.is_some();
    }
    Ok(!affected || occupied)
}

/// Removes bound-list entries whose node left the document, and the replay entries `removed`
/// names by position, then renumbers the `replay_index` of every surviving part.
pub fn prune(owner: &mut Writer, doc: &mut Document, removed: impl Fn(usize) -> bool) -> Result<()> {
    let x = doc.required(doc.root(), "x_ck")?;
    let replay = doc.member(x, "replay")?;
    let mut renumbered = Table::new(owner)?;
    let mut changed = false;
    let mut links = Table::new(owner)?;
    for list in bound_lists(doc, x)?.into_iter().flatten() {
        let mut kept = 0;
        doc.retain_children(list, |doc, entry| {
            let orphan = match doc.origin(entry)? {
                Some((node, _)) => !attached(doc, node, &mut links)?,
                None => false,
            };
            let gone = orphan || (Some(list) == replay && removed(renumbered.len()));
            if Some(list) == replay {
                renumbered.push((!gone).then_some(kept))?;
                changed |= gone;
            }
            if gone {
                doc.unbind_origin(entry)?;
            } else {
                kept += 1;
            }
            Ok(!gone)
        })?;
    }
    if changed {
        renumber(doc, &renumbered)?;
    }
    Ok(())
}

/// Rewrites each part's `replay_index` through `renumbered` (old position to new).
fn renumber(doc: &mut Document, renumbered: &[Option<usize>]) -> Result<()> {
    let messages = doc.required(doc.root(), "messages")?;
    let mut message = doc.node(messages)?.first;
    while let Some(current) = message {
        message = doc.node(current)?.next;
        let Some(content) = doc.member(current, "content")? else {
            continue;
        };
        let mut next = doc.node(content)?.first;
        while let Some(part) = next {
            next = doc.node(part)?.next;
            if !matches!(doc.node(part)?.value, Value::Object) {
                continue;
            }
            if let Some(index) = doc.member(part, "replay_index")? {
                let old = usize::try_from(doc.unsigned(index)?).map_err(|_| Error::Schema)?;
                let new = renumbered.get(old).copied().flatten().ok_or(Error::Schema)?;
                doc.replace(index, Value::Unsigned(new as u64))?;
            }
        }
    }
    Ok(())
}

/// One pass over the origins of a fixed tree. A replacement can leave the old children's
/// parent pointers intact, so check membership in each parent's list once.
#[derive(Default)]
pub struct Links {
    indexed: bool,
    linked: bool,
}

pub fn attached(doc: &Document, mut node: usize, links: &mut Table<Links>) -> Result<bool> {
    while node != doc.root() {
        let Some(parent) = doc.node(node)?.parent else {
            return Ok(false);
        };
        if !links.get(parent).is_some_and(|p| p.indexed) {
            while links.len() <= parent {
                links.push(Links::default())?;
            }
            links[parent].indexed = true;
            for child in doc.children(parent)? {
                while links.len() <= child {
                    links.push(Links::default())?;
                }
                links[child].linked |= doc.node(child)?.parent == Some(parent);
            }
        }
        if !links.get(node).is_some_and(|n| n.linked) {
            return Ok(false);
        }
        node = parent;
    }
    Ok(true)
}

fn replay(doc: &Document) -> Result<Option<usize>> {
    match doc.member(doc.root(), "x_ck")? {
        Some(x) => doc.member(x, "replay"),
        None => Ok(None),
    }
}

/// Whether replay `entry` is a compaction item: its protocol-neutral `compaction` marker.
pub fn compaction(doc: &Document, entry: usize) -> Result<bool> {
    Ok(match doc.member(entry, "compaction")? {
        Some(marker) => matches!(doc.node(marker)?.value, Value::Bool(true)),
        None => false,
    })
}

fn own(doc: &Document, tag: usize, producer: Producer<'_>) -> Result<bool> {
    Ok(doc.string_is(doc.required(tag, "provider")?, producer.provider)?
        && doc.string_is(doc.required(tag, "credential")?, producer.credential)?)
}

fn is(doc: &Document, part: usize, kind: &str) -> Result<bool> {
    match doc.member(part, "type")? {
        Some(node) => doc.string_is(node, kind),
        None => Ok(false),
    }
}
