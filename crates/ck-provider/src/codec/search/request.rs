//! Hosted web search declarations shared by destinations that can run a live search.
use crate::boundary::is;
use crate::codec::{
    Result,
    client_tools::kind_is,
    document::{Document, Value},
};

pub(in crate::codec) fn kind(doc: &Document, node: usize) -> Result<bool> {
    Ok(is(doc, node, "type", "web_search")?
        || is(doc, node, "type", "web_search_preview")?
        || is(doc, node, "type", "web_search_preview_2025_03_11")?
        || is(doc, node, "type", "web_search_2025_08_26")?)
}

pub(in crate::codec) fn chat_options(doc: &Document) -> Result<Option<usize>> {
    let root = doc.root();
    // The only supported Chat allow-list requires one client function.
    if let Some(choice) = doc.member(root, "tool_choice")?
        && kind_is(doc, choice, "allowed_tools")?
    {
        return Ok(None);
    }
    for entry in doc.origins(root)? {
        if is(doc, entry, "protocol", "chat")?
            && is(doc, entry, "pointer", "/web_search_options")?
            && let Some(options) = doc.member(entry, "value")?
            && matches!(doc.node(options)?.value, Value::Object)
        {
            return Ok(Some(options));
        }
    }
    Ok(None)
}

// A cached-only search must not silently become an external request.
pub(in crate::codec) fn live(doc: &Document, tool: usize) -> Result<bool> {
    Ok(match doc.member(tool, "external_web_access")? {
        Some(access) => matches!(doc.node(access)?.value, Value::Bool(true)),
        None => true,
    })
}

pub(in crate::codec) fn domain_fields(doc: &Document, options: usize) -> Result<[Option<usize>; 4]> {
    let optional = |parent, key: &str| -> Result<Option<usize>> {
        Ok(match doc.member(parent, key)? {
            Some(node) if matches!(doc.node(node)?.value, Value::Null) => None,
            value => value,
        })
    };
    let filters = optional(options, "filters")?.unwrap_or(options);
    Ok([
        optional(filters, "allowed_domains")?,
        doc.member(filters, "blocked_domains")?,
        doc.member(options, "excludeDomains")?,
        doc.member(options, "exclude_domains")?,
    ])
}
