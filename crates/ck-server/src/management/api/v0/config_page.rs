//! `limit` and `marker` of a collection, and its links.

use std::num::{NonZeroU32, NonZeroUsize};

use serde::Deserialize;
use utoipa::IntoParams;

use url::form_urlencoded::Serializer;

use super::Link;
use crate::management::api::{Management, admin::AdminError};

/// The page after `marker`, or `None` if it names no entry.
pub(super) fn page<T>(
    mut items: Vec<T>,
    limit: Option<NonZeroU32>,
    marker: Option<&str>,
    name: impl Fn(&T) -> &str,
) -> Option<(Vec<T>, Option<String>)> {
    skip(&mut items, marker, &name)?;
    let limit = limit.and_then(|n| NonZeroUsize::new(n.get() as usize));
    let next = take(&mut items, limit, |item| name(item).to_owned());
    Some((items, next))
}

pub(super) fn skip<T>(items: &mut Vec<T>, marker: Option<&str>, matches: impl Fn(&T) -> &str) -> Option<()> {
    skip_where(items, marker, |item, marker| matches(item) == marker)
}

pub(super) fn skip_where<T>(
    items: &mut Vec<T>,
    marker: Option<&str>,
    matches: impl Fn(&T, &str) -> bool,
) -> Option<()> {
    if let Some(marker) = marker {
        let last = items.iter().position(|item| matches(item, marker))?;
        items.drain(..=last);
    }
    Some(())
}

/// Trim a page and return its last marker only when more entries follow.
pub(super) fn take<T, I>(items: &mut Vec<T>, limit: Option<NonZeroUsize>, id: impl FnOnce(&T) -> I) -> Option<I> {
    let limit = limit?.get();
    if items.len() <= limit {
        return None;
    }
    items.truncate(limit);
    items.last().map(id)
}

/// A link to another page of the collection, relative to the URL of the answer: `segment`
/// is the last segment of its path, `query` what the page is asked with.
pub(super) fn link(rel: &'static str, segment: &str, query: &[(&str, Option<String>)]) -> Link {
    let mut encoded = Serializer::new(String::new());
    for (name, value) in query {
        if let Some(value) = value {
            encoded.append_pair(name, value);
        }
    }
    let encoded = encoded.finish();
    let href = if encoded.is_empty() {
        segment.to_owned()
    } else {
        format!("{segment}?{encoded}")
    };
    Link { rel, href: href.into() }
}

/// The part of a listing to answer.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct PageQuery {
    /// Most entries to answer, at least 1; all of them when absent.
    #[param(minimum = 1)]
    limit: Option<u64>,
    /// `marker` of a `next` link: answers the entries after that one.
    marker: Option<String>,
}

/// The entries of `all` that `query` asks for, and the `next` link of `resource` while some
/// are left.
pub(super) fn linked_page<T>(
    state: &Management,
    mut all: Vec<T>,
    query: &PageQuery,
    resource: &str,
    id: impl Fn(&T) -> String,
) -> Result<(Vec<T>, Vec<Link>), AdminError> {
    let invalid = |detail| AdminError::new(state, 400, "invalid_query", detail);
    skip_where(&mut all, query.marker.as_deref(), |entry, marker| id(entry) == marker)
        .ok_or_else(|| invalid("invalid marker: no entry has it"))?;
    let limit = query
        .limit
        .map(|n| {
            NonZeroUsize::new(usize::try_from(n).unwrap_or(usize::MAX))
                .ok_or_else(|| invalid("invalid limit: must be greater than zero"))
        })
        .transpose()?;
    let next = take(&mut all, limit, id).map(|marker| {
        link(
            "next",
            resource,
            &[("limit", limit.map(|n| n.to_string())), ("marker", Some(marker))],
        )
    });
    Ok((all, next.into_iter().collect()))
}
