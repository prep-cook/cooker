//! The force-mapped alias a client sees in place of the upstream model. New in lane L4: it
//! takes over the old execution arm's response rewrite (546ca49d
//! crates/ck-server/src/inference/dispatch.rs:1773-1846 `rewrite_model`, Go
//! `rewriteModelInResponse`), which set each model path a response document has — `model`,
//! `modelVersion`, `response.model`, `response.modelVersion`, `message.model` — and kept every
//! other member.
use ck_provider::codec::{
    Error, Result,
    document::{Document, Name, Value},
    encode::Encoder,
};

const ROOT: &[&str] = &["model", "modelVersion"];
const NESTED: [(&str, &[&str]); 2] = [("response", &["model", "modelVersion"]), ("message", &["model"])];

/// Writes `node` of `doc`; with an alias, an object's model paths carry the alias.
pub(crate) fn write(doc: &Document, node: usize, alias: Option<&str>, e: &mut Encoder<'_, '_>) -> Result<()> {
    match alias {
        Some(alias) if matches!(doc.node(node)?.value, Value::Object) => object(doc, node, alias, ROOT, true, e),
        _ => doc.write(node, e),
    }
}

/// Writes object `node` with each member named in `names` replaced by the alias, and, at the
/// top, the `response` and `message` objects with theirs.
fn object(doc: &Document, node: usize, alias: &str, names: &[&str], top: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    for (i, child) in doc.children(node)?.enumerate() {
        if i > 0 {
            e.bytes(b",")?;
        }
        let name = doc.node(child)?.name.ok_or(Error::Schema)?;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        if named(doc, name, names)? {
            e.string(alias)?;
            continue;
        }
        let mut nested = None;
        if top && matches!(doc.node(child)?.value, Value::Object) {
            for (parent, inner) in NESTED {
                if doc.name_is(name, parent)? {
                    nested = Some(inner);
                }
            }
        }
        match nested {
            Some(inner) => object(doc, child, alias, inner, false, e)?,
            None => doc.write(child, e)?,
        }
    }
    e.bytes(b"}")
}

fn named(doc: &Document, name: Name, names: &[&str]) -> Result<bool> {
    for key in names {
        if doc.name_is(name, key)? {
            return Ok(true);
        }
    }
    Ok(false)
}
