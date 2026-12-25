//! `limit` and `marker` of a collection, and its links.

use std::num::NonZeroU32;

use url::form_urlencoded::Serializer;

use super::Link;

/// The page of `items` that starts after the item named `marker` and holds at most
/// `limit` of them, all without a limit, and the marker of the next page when items
/// follow. `None` for a marker that names no item.
pub(super) fn page<T>(
    mut items: Vec<T>,
    limit: Option<NonZeroU32>,
    marker: Option<&str>,
    name: impl Fn(&T) -> &str,
) -> Option<(Vec<T>, Option<String>)> {
    if let Some(marker) = marker {
        let last = items.iter().position(|item| name(item) == marker)?;
        items.drain(..=last);
    }
    let limit = limit.map_or(usize::MAX, |limit| limit.get() as usize);
    let more = items.len() > limit;
    items.truncate(limit);
    let next = more.then(|| items.last().map(|item| name(item).to_owned())).flatten();
    Some((items, next))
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
