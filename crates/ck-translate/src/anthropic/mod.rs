// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/anthropic/mod.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::anthropic`)
use ck_provider::boundary::{is, mapped, member, object, string};
pub(crate) use ck_provider::codec::anthropic::*;
use ck_provider::codec::table::Table;

mod content;

pub mod egress;

pub mod request;
