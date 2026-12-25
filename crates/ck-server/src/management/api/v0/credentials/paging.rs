//! The pages of a list: at most `limit` items, from the one after `marker` on.

use serde::Deserialize;
use utoipa::IntoParams;

use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::v0::Link;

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
    if items.len() <= limit {
        return Ok(Vec::new());
    }
    items.truncate(limit);
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in filters {
        query.extend_pairs(value.map(|value| (name, value)));
    }
    query.append_pair("limit", &limit.to_string());
    query.append_pair("marker", items.last().map_or("", id));
    let next = Link {
        rel: "next",
        href: format!("?{}", query.finish()).into(),
    };
    Ok(vec![next])
}

/// Drops the models up to the one that `marker` names.
pub(super) fn skip_models<T>(
    state: &Management,
    models: &mut Vec<T>,
    marker: Option<&str>,
    id: impl Fn(&T) -> &str,
) -> Result<(), AdminError> {
    let Some(marker) = marker else { return Ok(()) };
    let at = models.iter().position(|model| id(model) == marker);
    let at = at.ok_or_else(|| AdminError::new(state, 400, "invalid_query", "the marker names no model"))?;
    models.drain(..=at);
    Ok(())
}
