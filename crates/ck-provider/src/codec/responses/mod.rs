// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/mod.rs
//! Responses HTTP boundary codecs over the canonical mapped stream.

pub mod audio;

pub mod image;
pub mod request;
pub mod response;
pub mod snapshot;
pub mod usage;

use crate::boundary::{chat_effort, is, mapped, member, object, string};
use crate::codec::table::Table;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
};

pub fn merge(doc: &mut Document, target: usize, incoming: usize) -> Result<()> {
    while let Some(field) = doc.node(incoming)?.first {
        doc.detach(incoming, field)?;
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        let mut found = None;
        for child in doc.children(target)? {
            if doc.names_equal(name, doc.node(child)?.name.ok_or(Error::Schema)?)? {
                found = Some(child);
                break;
            }
        }
        if let Some(existing) = found {
            if matches!(doc.node(existing)?.value, Value::Object) && matches!(doc.node(field)?.value, Value::Object) {
                merge(doc, existing, field)?;
            } else {
                doc.transplant(existing, field)?;
            }
        } else {
            doc.append(target, field)?;
        }
    }
    Ok(())
}
