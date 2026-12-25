// The client side; the upstream side and the grammar both sides share are in `ck_provider::codec::anthropic`.
use ck_provider::boundary::{is, mapped, member, object, string};
pub(crate) use ck_provider::codec::anthropic::*;
use ck_provider::codec::table::Table;

mod content;

pub mod egress;

pub mod request;
