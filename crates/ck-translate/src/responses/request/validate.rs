// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/request/validate.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::responses::request::validate`)
pub(crate) use ck_provider::codec::responses::request::validate::*;
use ck_provider::codec::{RequestView, Result};

pub(super) fn ingress(view: RequestView<'_>) -> Result<()> {
    check(view, "codex", true)
}
