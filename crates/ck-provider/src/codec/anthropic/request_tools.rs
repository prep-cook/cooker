//! Responses tools that do not have a native Messages declaration.
use super::is;
use crate::codec::client_tools::{ClientTool, ClientTools, from_responses, kind_is, opaque_item, text};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};
use std::collections::{HashMap, HashSet};

/// Leave ordinary declarations on the original encoder, including their field order.
pub(crate) fn client_tools(doc: &Document) -> Result<ClientTools> {
    if !from_responses(doc)? {
        return Ok(ClientTools::default());
    }
    if let Some(entries) = doc.member(doc.required(doc.root(), "x_ck")?, "tools")? {
        for entry in doc.children(entries)? {
            let declaration = doc.required(entry, "declaration")?;
            if kind_is(doc, declaration, "namespace")? || kind_is(doc, declaration, "custom")? {
                return ClientTools::of(doc);
            }
        }
    }
    for message in doc.children(doc.required(doc.root(), "messages")?)? {
        if let Some(item) = opaque_item(doc, message)?
            && kind_is(doc, item, "additional_tools")?
        {
            return ClientTools::of(doc);
        }
    }
    Ok(ClientTools::default())
}

/// The declared tools by namespace and name.
type Declared<'a> = HashMap<(&'a str, &'a str), &'a ClientTool>;

fn chosen<'a>(doc: &Document, choice: usize, tools: &Declared<'a>) -> Result<Option<&'a str>> {
    let custom = kind_is(doc, choice, "custom")?;
    if !custom && !kind_is(doc, choice, "function")? {
        return Ok(None);
    }
    let holder = doc.member(choice, "function")?.unwrap_or(choice);
    let name = text(doc, doc.required(holder, "name")?)?;
    let namespace = doc
        .member(choice, "namespace")?
        .map(|n| text(doc, n))
        .transpose()?
        .unwrap_or_default();
    let tool = tools
        .get(&(namespace.as_str(), name.as_str()))
        .copied()
        .filter(|t| t.custom == custom)
        .ok_or(Error::Schema)?;
    Ok(Some(&tool.wire))
}

/// Messages has no allow-list. Offer just those declarations, with `any` for a required
/// choice among several. A direct choice, unlike a list, keeps all declarations visible.
pub(super) fn choice<'a>(doc: &Document, node: usize, tools: &'a ClientTools) -> Result<(&'static str, Vec<&'a str>)> {
    let declared: Declared<'a> = tools
        .iter()
        .map(|tool| ((&*tool.namespace, &*tool.name), tool))
        .collect();
    if !kind_is(doc, node, "allowed_tools")? {
        return Ok(("tool", vec![chosen(doc, node, &declared)?.ok_or(Error::Unsupported)?]));
    }
    let list = doc.required(node, "tools")?;
    if !matches!(doc.node(list)?.value, Value::Array) {
        return Err(Error::Schema);
    }
    let mut names = Vec::new();
    for tool in doc.children(list)? {
        names.extend(chosen(doc, tool, &declared)?);
    }
    if is(doc, node, "mode", "auto")? {
        return Ok(("auto", names));
    }
    if !is(doc, node, "mode", "required")? || names.is_empty() {
        return Err(Error::Unsupported);
    }
    Ok((if names.len() == 1 { "tool" } else { "any" }, names))
}

pub(super) fn write(doc: &Document, tools: &ClientTools, e: &mut Encoder<'_, '_>) -> Result<bool> {
    // A set: the list and the declarations are both as long as the client likes.
    let allowed: Option<HashSet<&str>> = match doc.member(doc.root(), "tool_choice")? {
        Some(node) if kind_is(doc, node, "allowed_tools")? => Some(choice(doc, node, tools)?.1.into_iter().collect()),
        _ => None,
    };
    let mut first = true;
    for tool in tools.iter() {
        if allowed
            .as_ref()
            .is_some_and(|names| !names.contains(tool.wire.as_str()))
        {
            continue;
        }
        e.bytes(if first { br#","tools":[{"# } else { b",{" })?;
        first = false;
        tool.write(doc, "input_schema", e)?;
        if let Some(strict) = tool.strict(doc)? {
            e.bytes(b",\"strict\":")?;
            doc.write(strict, e)?;
        }
        e.bytes(b"}")?;
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(!first)
}
