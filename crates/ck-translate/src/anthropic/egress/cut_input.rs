use super::*;
use ck_provider::codec::{json, source::Source};

pub(super) fn import(
    owner: &mut Writer,
    doc: &mut Document,
    fragments: usize,
    incomplete: bool,
) -> Result<Option<usize>> {
    let raw = encode::scratch(owner, |e| {
        for fragment in doc.children(fragments)? {
            let mut chars = doc.chars(fragment)?;
            while let Some(c) = chars.next_scalar()? {
                e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
            }
        }
        Ok(())
    })?;
    if !incomplete {
        return doc.import_json(owner, raw).map(Some);
    }
    let mut source = Source::new(owner)?;
    source.push_scratch(raw)?;
    let mut scan = json::Scanner::new(owner, source.len())?;
    if let Err(error) = scan.advance(&source) {
        return if json::not_json(&error) { Ok(None) } else { Err(error) };
    }
    if scan.nodes().is_empty() {
        return Ok(None);
    }
    let root = scan.pending_node(&source, 0)?;
    if root.kind != json::Kind::Object {
        return Ok(None);
    }
    // The scanner already indexes complete values even while their parent is open.
    let object = encode::scratch(owner, |e| {
        e.bytes(b"{")?;
        let mut child = root.first;
        let mut comma = false;
        while let Some(index) = child {
            let Some(node) = scan.completed_node(&source, index)? else {
                break;
            };
            if comma {
                e.bytes(b",")?;
            }
            e.span(&source, node.key.ok_or(Error::Schema)?)?;
            e.bytes(b":")?;
            e.span(&source, node.span)?;
            comma = true;
            child = node.next;
        }
        e.bytes(b"}")
    })?;
    doc.import_json(owner, object).map(Some)
}
