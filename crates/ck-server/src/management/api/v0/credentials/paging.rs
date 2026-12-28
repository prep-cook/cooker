//! The pages of a list: at most `limit` items, from the one after `marker` on.

use std::num::NonZeroUsize;

use serde::Deserialize;
use utoipa::IntoParams;

use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::v0::{Link, config_page};

/// The most items of a page.
const MAX_LIMIT: usize = 1000;

/// Which part of a list to send.
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(crate) struct PageQuery {
    /// The most items to send, from 1 to 1000. All of them without it.
    #[param(minimum = 1, maximum = 1000)]
    pub(super) limit: Option<usize>,
    /// Where the page starts; copied from the `next` link.
    pub(super) marker: Option<String>,
}

/// Cuts `items`, which start behind the marker, to `limit` and links to the rest.
pub(super) fn page<T>(
    state: &Management,
    items: &mut Vec<T>,
    limit: Option<usize>,
    id: impl Fn(&T) -> &str,
    filters: &[(&str, Option<&str>)],
) -> Result<Vec<Link>, AdminError> {
    let Some(limit) = limit else { return Ok(Vec::new()) };
    if !(1..=MAX_LIMIT).contains(&limit) {
        let detail = "limit must be from 1 to 1000";
        return Err(AdminError::new(state, 400, "invalid_query", detail));
    }
    let Some(marker) = config_page::take(items, NonZeroUsize::new(limit), |item| id(item).to_owned()) else {
        return Ok(Vec::new());
    };
    let mut query: Vec<_> = filters.iter().map(|(k, v)| (*k, v.map(str::to_owned))).collect();
    query.push(("limit", Some(limit.to_string())));
    query.push(("marker", Some(marker)));
    Ok(vec![config_page::link("next", "", &query)])
}

/// Drops the models up to the one that `marker` names.
pub(super) fn skip_models<T>(
    state: &Management,
    models: &mut Vec<T>,
    marker: Option<&str>,
    id: impl Fn(&T) -> &str,
) -> Result<(), AdminError> {
    config_page::skip(models, marker, id)
        .ok_or_else(|| AdminError::new(state, 400, "invalid_query", "the marker names no model"))
}
