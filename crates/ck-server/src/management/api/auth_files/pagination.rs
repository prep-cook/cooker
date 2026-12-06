use super::{Credential, Response, StatusCode, Value, list_name, path_of, reply_ordered, runtime_only};
use ck_provider::gostr::GoStr;
use std::sync::Arc;

pub(super) fn paginated_files(
    mut matching: Vec<Arc<Credential>>,
    page: usize,
    page_size: usize,
    observed: String,
    list_entry: impl Fn(&Credential) -> Option<Value>,
) -> Response {
    // Paginated listings count only listable credentials (Go `isAuthFileListable`).
    matching.retain(|c| path_of(c).is_some_and(|p| p.exists() || !c.disabled) || (runtime_only(c) && !c.disabled));
    matching.sort_by(|a, b| {
        let (na, nb) = (list_name(a), list_name(b));
        na.go_lower()
            .cmp(&nb.go_lower())
            .then_with(|| na.cmp(&nb))
            .then_with(|| a.id.cmp(&b.id))
    });
    let total = matching.len();
    let start = ((page - 1).saturating_mul(page_size)).min(total);
    let end = (start + page_size).min(total);
    let files: Vec<Value> = matching[start..end].iter().filter_map(|c| list_entry(c)).collect();
    reply_ordered(
        StatusCode::OK,
        [
            ("observed_at", observed.into()),
            ("files", Value::Array(files)),
            ("total", total.into()),
            ("page", page.into()),
            ("page_size", page_size.into()),
            ("has_more", (end < total).into()),
        ],
    )
}
