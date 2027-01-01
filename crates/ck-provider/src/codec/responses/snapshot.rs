use crate::codec::{
    Error, Result,
    chat::request::strings::name_text,
    document::{Document, Value},
    encode::Encoder,
};
use ck_stream::Writer;
use std::collections::HashMap;

pub(super) fn array_tail(
    owner: &mut Writer,
    old: &Document,
    previous: Option<usize>,
    incoming: &Document,
    node: usize,
    snapshot: bool,
) -> Result<Document> {
    if !matches!(incoming.node(node)?.value, Value::Array) {
        return Err(Error::Schema);
    }
    let mut skip = 0;
    if snapshot && let Some(previous) = previous {
        let mut new = incoming.children(node)?;
        for item in old.children(previous)? {
            let next = new.next().ok_or(Error::Schema)?;
            if !equal(old, item, incoming, next)? {
                return Err(Error::Schema);
            }
            skip += 1;
        }
    }
    super::mapped(owner, |e| {
        e.bytes(b"[")?;
        for (i, item) in incoming.children(node)?.skip(skip).enumerate() {
            if i > 0 {
                e.bytes(b",")?;
            }
            incoming.write(item, e)?;
        }
        e.bytes(b"]")
    })
}
/// Whether two actions of a web search differ in nothing but the sources they list.
pub(super) fn same_search(a: &Document, an: usize, b: &Document, bn: usize) -> Result<bool> {
    let fields = |doc: &Document, node: usize| -> Result<HashMap<String, usize>> {
        let mut fields = HashMap::new();
        for field in doc.children(node)? {
            let name = name_text(doc, doc.node(field)?.name.ok_or(Error::Schema)?)?;
            if name != "sources" {
                fields.insert(name.to_string(), field);
            }
        }
        Ok(fields)
    };
    if !matches!((a.node(an)?.value, b.node(bn)?.value), (Value::Object, Value::Object)) {
        return Ok(false);
    }
    let (af, bf) = (fields(a, an)?, fields(b, bn)?);
    if af.len() != bf.len() {
        return Ok(false);
    }
    for (name, field) in af {
        let Some(&other) = bf.get(&name) else { return Ok(false) };
        if !equal(a, field, b, other)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn equal(a: &Document, an: usize, b: &Document, bn: usize) -> Result<bool> {
    match (a.node(an)?.value, b.node(bn)?.value) {
        (Value::Object, Value::Object) => {
            if a.children(an)?.count() != b.children(bn)?.count() {
                return Ok(false);
            }
            let mut fields = HashMap::new();
            for bf in b.children(bn)? {
                let name = name_text(b, b.node(bf)?.name.ok_or(Error::Schema)?)?;
                fields.entry(name).or_insert(bf);
            }
            for af in a.children(an)? {
                let Some(&bf) = fields.get(&name_text(a, a.node(af)?.name.ok_or(Error::Schema)?)?) else {
                    return Ok(false);
                };
                if !equal(a, af, b, bf)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Array, Value::Array) => {
            let mut bfields = b.children(bn)?;
            for af in a.children(an)? {
                let Some(bf) = bfields.next() else { return Ok(false) };
                if !equal(a, af, b, bf)? {
                    return Ok(false);
                }
            }
            Ok(bfields.next().is_none())
        }
        (Value::String(_) | Value::Text(_) | Value::Id(_), Value::String(_) | Value::Text(_) | Value::Id(_)) => {
            let mut a = a.chars(an)?;
            let mut b = b.chars(bn)?;
            loop {
                let c = a.next_scalar()?;
                if c != b.next_scalar()? {
                    return Ok(false);
                }
                if c.is_none() {
                    return Ok(true);
                }
            }
        }
        (Value::Number(at), Value::Number(bt)) => {
            let mut ac = a.source(at)?.cursor(at.span)?;
            let mut bc = b.source(bt)?.cursor(bt.span)?;
            loop {
                let c = ac.next_byte()?;
                if c != bc.next_byte()? {
                    return Ok(false);
                }
                if c.is_none() {
                    return Ok(true);
                }
            }
        }
        (Value::Unsigned(a), Value::Unsigned(b)) => Ok(a == b),
        (Value::Bool(a), Value::Bool(b)) => Ok(a == b),
        (Value::Null, Value::Null) => Ok(true),
        _ => Ok(false),
    }
}
pub(super) fn append_array(doc: &mut Document, parent: usize, name: &'static str, incoming: Document) -> Result<()> {
    let array = doc.absorb(incoming)?;
    let target = match doc.member(parent, name)? {
        Some(n) => n,
        None => doc.set(parent, name, Value::Array)?,
    };
    while let Some(child) = doc.node(array)?.first {
        doc.detach(array, child)?;
        doc.append(target, child)?;
    }
    Ok(())
}
pub(super) fn write_logprobs(doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"logprobs\":{\"content\":")?;
    doc.write(doc.root(), e)?;
    e.bytes(b"}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::chat::request::scale_tests::with_document;

    /// Scanning one object for every member of the other would take minutes.
    #[test]
    fn large_objects_compare_member_by_member() {
        let mut same = serde_json::Map::new();
        for i in 0..2000 {
            same.insert(format!("{}{i}", "n".repeat(1000)), i.into());
        }
        let mut changed = same.clone();
        changed.insert(format!("{}0", "n".repeat(1000)), 1.into());
        let input = serde_json::json!({"a": same, "b": same, "c": changed});
        with_document(&input, |doc, _| {
            let a = doc.required(doc.root(), "a")?;
            assert!(equal(&doc, a, &doc, doc.required(doc.root(), "b")?)?);
            assert!(!equal(&doc, a, &doc, doc.required(doc.root(), "c")?)?);
            Ok(())
        })
        .unwrap();
    }
}
