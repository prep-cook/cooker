// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/mod.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::responses`)
use ck_provider::boundary::{is, mapped, member, string};
pub(crate) use ck_provider::codec::responses::*;
use ck_provider::codec::table::Table;
use ck_provider::codec::{Result, document::Document};

mod audio;

mod content;

pub mod count;

pub mod egress;
pub mod history;

mod image;

mod opaque;

pub mod request;

mod usage;

fn move_field(doc: &mut Document, from: usize, name: &str, to: usize, target: &'static str) -> Result<Option<usize>> {
    let Some(node) = doc.remove(from, name)? else {
        return Ok(None);
    };
    doc.rename(node, target)?;
    doc.append(to, node)?;
    Ok(Some(node))
}
