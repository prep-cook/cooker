// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini/egress.rs
use super::mapped;
use ck_provider::codec::{
    Error, Result,
    document::{Document, Name, Value},
    encode::Encoder,
};
use ck_stream::Writer;

pub(super) fn fields(
    doc: &Document,
    parent: usize,
    skip: &[&str],
    first: &mut bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    for node in doc.children(parent)? {
        let name = doc.node(node)?.name.ok_or(Error::Schema)?;
        if skip
            .iter()
            .try_fold(false, |found, key| Ok::<_, Error>(found || doc.name_is(name, key)?))?
        {
            continue;
        }
        if !std::mem::replace(first, false) {
            e.bytes(b",")?;
        }
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        doc.write(node, e)?;
    }
    Ok(())
}
/// Writes the response identity's members; a force-mapped `alias` replaces the `modelVersion`
/// it has ([`crate::alias`]).
pub(super) fn identity_fields(
    identity: &Document,
    alias: Option<&str>,
    first: &mut bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let Some(alias) = alias else {
        return fields(identity, identity.root(), &[], first, e);
    };
    for node in identity.children(identity.root())? {
        let name = identity.node(node)?.name.ok_or(Error::Schema)?;
        if !std::mem::replace(first, false) {
            e.bytes(b",")?;
        }
        identity.write_name(name, e)?;
        e.bytes(b":")?;
        if identity.name_is(name, "modelVersion")? {
            e.string(alias)?;
        } else {
            identity.write(node, e)?;
        }
    }
    Ok(())
}
/// Writes a streamed candidate: its held part and its members.
pub(super) fn candidate(
    e: &mut Encoder<'_, '_>,
    index: Option<u64>,
    part: Option<&Document>,
    members: Option<&Document>,
) -> Result<()> {
    e.bytes(b"{")?;
    let mut first = true;
    if let Some(index) = index {
        e.bytes(b"\"index\":")?;
        e.unsigned(index)?;
        first = false;
    }
    let content = members.map(|m| m.member(m.root(), "content")).transpose()?.flatten();
    if part.is_some() || content.is_some() {
        if !std::mem::replace(&mut first, false) {
            e.bytes(b",")?;
        }
        e.bytes(b"\"content\":{\"role\":\"model\"")?;
        if let Some(part) = part {
            e.bytes(b",\"parts\":[")?;
            part.write(part.root(), e)?;
            e.bytes(b"]")?;
        }
        if let (Some(members), Some(content)) = (members, content) {
            fields(members, content, &[], &mut false, e)?;
        }
        e.bytes(b"}")?;
    }
    if let Some(members) = members {
        fields(members, members.root(), &["content"], &mut first, e)?;
    }
    e.bytes(b"}")
}
/// A copy of object `old` with the members of `parent` in `doc` not named in `skip`; they
/// replace same-named members. Rebuilding keeps a repeatedly updated object bounded.
pub(super) fn merged(
    owner: &mut Writer,
    old: Option<&Document>,
    doc: &Document,
    parent: usize,
    skip: &[&str],
) -> Result<Document> {
    mapped(owner, |e| {
        e.bytes(b"{")?;
        merge(old.map(|old| (old, old.root())), doc, parent, skip, true, e)?;
        e.bytes(b"}")
    })
}
/// Writes the members of `old` that `parent` does not replace, then those of `parent` not named
/// in `skip`. With `nested`, a candidate `content` object in both merges its members the same way.
fn merge(
    old: Option<(&Document, usize)>,
    doc: &Document,
    parent: usize,
    skip: &[&str],
    nested: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let skipped = |name| {
        skip.iter()
            .try_fold(false, |found, key| Ok::<_, Error>(found || doc.name_is(name, key)?))
    };
    let mut first = true;
    let mut content = None;
    for node in old.map(|(o, n)| o.children(n)).transpose()?.into_iter().flatten() {
        let (old, _) = old.ok_or(Error::Schema)?;
        let name = old.node(node)?.name.ok_or(Error::Schema)?;
        let mut replaced = false;
        for other in doc.children(parent)? {
            let other = doc.node(other)?.name.ok_or(Error::Schema)?;
            replaced = replaced || (!skipped(other)? && same_name(old, name, doc, other)?);
        }
        if replaced && nested && old.name_is(name, "content")? && matches!(old.node(node)?.value, Value::Object) {
            content = Some((old, node));
        } else if !replaced {
            comma(&mut first, e)?;
            old.write_name(name, e)?;
            e.bytes(b":")?;
            old.write(node, e)?;
        }
    }
    for node in doc.children(parent)? {
        let name = doc.node(node)?.name.ok_or(Error::Schema)?;
        if skipped(name)? {
            continue;
        }
        comma(&mut first, e)?;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        match content {
            Some(old) if doc.name_is(name, "content")? && matches!(doc.node(node)?.value, Value::Object) => {
                e.bytes(b"{")?;
                merge(Some(old), doc, node, &[], false, e)?;
                e.bytes(b"}")?;
            }
            _ => doc.write(node, e)?,
        }
    }
    Ok(())
}
fn comma(first: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if std::mem::replace(first, false) {
        Ok(())
    } else {
        e.bytes(b",")
    }
}
fn same_name(a: &Document, x: Name, b: &Document, y: Name) -> Result<bool> {
    let (mut left, mut right) = (a.name_chars(x)?, b.name_chars(y)?);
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
