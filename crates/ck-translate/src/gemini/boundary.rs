// The client side; the upstream side and the grammar both sides share are in `ck_provider::codec::gemini`.
use ck_provider::boundary::{is, mapped, string};
pub(crate) use ck_provider::codec::gemini::*;
use ck_provider::codec::table::Table;

pub mod egress;

pub mod request;

mod request_content;
