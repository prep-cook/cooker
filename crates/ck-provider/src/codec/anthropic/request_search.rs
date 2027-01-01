//! A foreign search request uses basic search: it needs neither code execution nor a model-specific beta.
use super::{is, member};
use crate::codec::{
    Error, Result,
    client_tools::kind_is,
    document::{Document, Value},
    encode::Encoder,
};

pub(super) fn kind(doc: &Document, node: usize) -> Result<bool> {
    Ok(is(doc, node, "type", "web_search")?
        || is(doc, node, "type", "web_search_preview")?
        || is(doc, node, "type", "web_search_preview_2025_03_11")?
        || is(doc, node, "type", "web_search_2025_08_26")?)
}

/// The options object, if the client requested a live search the destination can run.
pub(super) fn options(doc: &Document, enabled: bool) -> Result<Option<usize>> {
    if !enabled {
        return Ok(None);
    }
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    if is(doc, x, "original_protocol", "chat")? {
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
        return Ok(None);
    }
    let Some(tools) = doc.member(x, "tools")? else {
        return Ok(None);
    };
    let responses = is(doc, x, "original_protocol", "responses")?;
    let gemini = is(doc, x, "original_protocol", "gemini")?;
    for entry in doc.children(tools)? {
        if responses {
            if let Some(tool) = live_search(doc, entry)? {
                return Ok(Some(tool));
            }
        } else if gemini
            && let Some(tool) = doc
                .member(entry, "googleSearch")?
                .or(doc.member(entry, "google_search")?)
            && matches!(doc.node(tool)?.value, Value::Object)
        {
            return Ok(Some(tool));
        }
    }
    Ok(None)
}

// A cached-only search must not silently become an external request.
fn live_search(doc: &Document, entry: usize) -> Result<Option<usize>> {
    let tool = doc.required(entry, "declaration")?;
    if !kind(doc, tool)? {
        return Ok(None);
    }
    if let Some(access) = doc.member(tool, "external_web_access")?
        && !matches!(doc.node(access)?.value, Value::Bool(true))
    {
        return Ok(None);
    }
    Ok(Some(tool))
}

fn domain_fields(doc: &Document, options: usize) -> Result<[Option<usize>; 4]> {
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

fn domains(doc: &Document, [allowed, blocked, camel, snake]: [Option<usize>; 4]) -> Result<[Option<usize>; 2]> {
    let mut lists = [allowed, blocked.or(camel).or(snake)];
    for list in &mut lists {
        if let Some(node) = *list
            && doc.node(node)?.first.is_none()
        {
            *list = None;
        }
    }
    Ok(lists)
}

pub(super) fn validate(doc: &Document, options: usize) -> Result<()> {
    let x = doc.required(doc.root(), "x_ck")?;
    if !is(doc, x, "original_protocol", "responses")? {
        return validate_options(doc, options);
    }
    // Only the first live declaration goes upstream, but all must be valid.
    for entry in doc.children(doc.required(x, "tools")?)? {
        if let Some(tool) = live_search(doc, entry)? {
            validate_options(doc, tool)?;
        }
    }
    Ok(())
}

fn validate_options(doc: &Document, options: usize) -> Result<()> {
    let fields = domain_fields(doc, options)?;
    for list in fields.into_iter().flatten() {
        if !matches!(doc.node(list)?.value, Value::Array) {
            return Err(Error::Schema);
        }
        for domain in doc.children(list)? {
            super::string(doc, domain)?;
        }
    }
    if let [Some(_), Some(_)] = domains(doc, fields)? {
        return Err(Error::Schema);
    }
    if let Some(limit) = doc.member(options, "max_uses")?
        && doc.unsigned(limit)? == 0
    {
        return Err(Error::Schema);
    }
    Ok(())
}

pub(super) fn write(doc: &Document, options: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(br#"{"type":"web_search_20250305","name":"web_search""#)?;
    member(doc, options, "max_uses", e)?;
    let [allowed, blocked] = domains(doc, domain_fields(doc, options)?)?;
    for (list, key) in [(allowed, "allowed_domains"), (blocked, "blocked_domains")] {
        if let Some(list) = list {
            e.bytes(b",")?;
            e.string(key)?;
            e.bytes(b":")?;
            doc.write(list, e)?;
        }
    }
    if let Some(location) = doc.member(options, "user_location")?
        && matches!(doc.node(location)?.value, Value::Object)
    {
        let place = doc.member(location, "approximate")?.unwrap_or(location);
        e.bytes(br#","user_location":{"type":"approximate""#)?;
        for key in ["city", "region", "country", "timezone"] {
            if let Some(value) = doc.member(place, key)?
                && !matches!(doc.node(value)?.value, Value::Null)
            {
                member(doc, place, key, e)?;
            }
        }
        e.bytes(b"}")?;
    }
    e.bytes(b"}")
}
