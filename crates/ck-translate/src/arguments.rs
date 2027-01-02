//! The arguments of a function call in a client's history.
use ck_provider::codec::{
    Result,
    document::{Document, Value},
    encode, json,
};
use ck_stream::{ScratchLease, Writer};

/// Replaces argument text by the JSON value it holds and gives its `arguments_format`. Text that
/// is no JSON, such as that of a call the output limit cut off, stays as sent; a destination
/// taking an object gets an empty one.
pub(crate) fn parse(owner: &mut Writer, doc: &mut Document, arguments: usize) -> Result<Value> {
    let lease = text(owner, doc, arguments)?;
    match doc.import_json(owner, lease) {
        Ok(parsed) => doc.transplant(arguments, parsed)?,
        Err(error) if json::not_json(&error) => return Ok(Value::Text("invalid_json")),
        Err(error) => return Err(error),
    }
    Ok(Value::Text("json"))
}

/// The decoded text of string `node`.
pub(crate) fn text(owner: &mut Writer, doc: &Document, node: usize) -> Result<ScratchLease> {
    encode::scratch(owner, |e| {
        let mut chars = doc.chars(node)?;
        while let Some(c) = chars.next_scalar()? {
            e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
        }
        Ok(())
    })
}
