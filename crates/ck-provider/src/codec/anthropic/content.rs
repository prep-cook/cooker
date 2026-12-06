// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/anthropic/content.rs
use crate::codec::{Result, document::Document};

pub(super) fn history(doc: &Document, node: usize) -> Result<Option<usize>> {
    let x = doc.required(doc.root(), "x_ck")?;
    let Some(order) = doc.member(x, "anthropic_order")? else {
        return Ok(None);
    };
    for entry in doc.origins(node)? {
        if doc.node(entry)?.parent == Some(order) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}
