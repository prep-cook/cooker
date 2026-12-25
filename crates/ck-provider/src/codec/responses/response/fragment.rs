use crate::codec::{
    Error, Result,
    document::{Characters, Document, Value},
};
use ck_stream::Writer;

pub(super) struct Logical<'a> {
    doc: &'a Document,
    next: Option<usize>,
    chars: Option<Characters<'a>>,
}
impl<'a> Logical<'a> {
    pub(super) fn new(doc: &'a Document, node: usize) -> Result<Self> {
        if matches!(doc.node(node)?.value, Value::Fragments) {
            Ok(Self {
                doc,
                next: doc.node(node)?.first,
                chars: None,
            })
        } else {
            Ok(Self {
                doc,
                next: None,
                chars: Some(doc.chars(node)?),
            })
        }
    }
    pub(super) fn next(&mut self) -> Result<Option<char>> {
        loop {
            if let Some(chars) = &mut self.chars
                && let Some(c) = chars.next_scalar()?
            {
                return Ok(Some(c));
            }
            let Some(node) = self.next else { return Ok(None) };
            self.next = self.doc.node(node)?.next;
            self.chars = Some(self.doc.chars(node)?);
        }
    }
}
pub(in super::super) fn suffix(
    owner: &mut Writer,
    old: &Document,
    node: Option<usize>,
    incoming: &Document,
    value: usize,
) -> Result<Document> {
    super::super::mapped(owner, |e| {
        let mut new = Logical::new(incoming, value)?;
        if let Some(node) = node {
            let mut previous = Logical::new(old, node)?;
            while let Some(c) = previous.next()? {
                if new.next()? != Some(c) {
                    return Err(Error::Schema);
                }
            }
        }
        e.bytes(b"\"")?;
        while let Some(c) = new.next()? {
            e.escaped(c.encode_utf8(&mut [0; 4]))?;
        }
        e.bytes(b"\"")
    })
}
pub(super) fn equal(a: &Document, an: usize, b: &Document, bn: usize) -> Result<bool> {
    let mut a = Logical::new(a, an)?;
    let mut b = Logical::new(b, bn)?;
    loop {
        let c = a.next()?;
        if c != b.next()? {
            return Ok(false);
        }
        if c.is_none() {
            return Ok(true);
        }
    }
}
