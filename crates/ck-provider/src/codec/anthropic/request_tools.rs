//! Responses tools that do not have a native Messages declaration.
use super::is;
use crate::codec::client_tools::{ClientTools, from_responses, kind_is, opaque_item, text};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};
use std::collections::HashSet;

/// Leave ordinary declarations on the original encoder, including their field order.
pub(crate) fn client_tools(doc: &Document) -> Result<ClientTools> {
    if !from_responses(doc)? {
        return Ok(ClientTools::default());
    }
    if let Some(choice) = doc.member(doc.root(), "tool_choice")?
        && kind_is(doc, choice, "allowed_tools")?
        && super::request_search::options(doc, true)?.is_some()
    {
        return ClientTools::of(doc);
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

/// A Responses allow-list can select search alongside ordinary functions.
pub(super) fn use_client(doc: &Document, client: &ClientTools, search: bool) -> Result<bool> {
    if !client.is_empty() {
        return Ok(true);
    }
    if search && let Some(choice) = doc.member(doc.root(), "tool_choice")? {
        return Ok(from_responses(doc)? && kind_is(doc, choice, "allowed_tools")?);
    }
    Ok(false)
}

/// A direct choice leaves every declaration visible, unlike an allow-list.
pub(super) fn check_search_name(doc: &Document, client: &ClientTools) -> Result<()> {
    if let Some(choice) = doc.member(doc.root(), "tool_choice")?
        && kind_is(doc, choice, "allowed_tools")?
    {
        return Ok(());
    }
    if client.by_wire("web_search").is_some() {
        return Err(Error::Unsupported);
    }
    if client.is_empty()
        && let Some(tools) = doc.member(doc.root(), "tools")?
    {
        for tool in doc.children(tools)? {
            if let Some(function) = doc.member(tool, "function")?
                && is(doc, function, "name", "web_search")?
            {
                return Err(Error::Unsupported);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum Tool<'a> {
    Function(&'a str),
    Search,
}

impl<'a> Tool<'a> {
    pub(super) fn wire(self) -> &'a str {
        match self {
            Self::Function(name) => name,
            Self::Search => "web_search",
        }
    }
}

fn chosen<'a>(doc: &Document, choice: usize, tools: &'a ClientTools) -> Result<Option<Tool<'a>>> {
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
        .declared(&namespace, &name)
        .filter(|t| t.custom == custom)
        .ok_or(Error::Schema)?;
    Ok(Some(Tool::Function(&tool.wire)))
}

/// Messages has no allow-list. Offer just those declarations, with `any` for a required
/// choice among several. A direct choice, unlike a list, keeps all declarations visible.
pub(super) fn choice<'a>(
    doc: &Document,
    node: usize,
    tools: &'a ClientTools,
    search: bool,
) -> Result<(&'static str, Vec<Tool<'a>>)> {
    if !kind_is(doc, node, "allowed_tools")? {
        return Ok(("tool", vec![chosen(doc, node, tools)?.ok_or(Error::Unsupported)?]));
    }
    let list = doc.required(node, "tools")?;
    if !matches!(doc.node(list)?.value, Value::Array) {
        return Err(Error::Schema);
    }
    let mut names = Vec::new();
    for tool in doc.children(list)? {
        if search && super::request_search::kind(doc, tool)? {
            names.push(Tool::Search);
        } else {
            names.extend(chosen(doc, tool, tools)?);
        }
    }
    if names.contains(&Tool::Search) && names.contains(&Tool::Function("web_search")) {
        return Err(Error::Unsupported);
    }
    if is(doc, node, "mode", "auto")? {
        return Ok(("auto", names));
    }
    if !is(doc, node, "mode", "required")? || names.is_empty() {
        return Err(Error::Unsupported);
    }
    Ok((if names.len() == 1 { "tool" } else { "any" }, names))
}

pub(super) fn write(
    doc: &Document,
    tools: &ClientTools,
    search: Option<usize>,
    e: &mut Encoder<'_, '_>,
) -> Result<bool> {
    // A set: the list and the declarations are both as long as the client likes.
    let allowed: Option<HashSet<Tool<'_>>> = match doc.member(doc.root(), "tool_choice")? {
        Some(node) if kind_is(doc, node, "allowed_tools")? => {
            Some(choice(doc, node, tools, search.is_some())?.1.into_iter().collect())
        }
        _ => None,
    };
    let mut first = true;
    for tool in tools.iter() {
        if allowed
            .as_ref()
            .is_some_and(|names| !names.contains(&Tool::Function(&tool.wire)))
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
    if let Some(options) = search
        && allowed.as_ref().is_none_or(|names| names.contains(&Tool::Search))
    {
        e.bytes(if first { br#","tools":["# } else { b"," })?;
        super::request_search::write(doc, options, e)?;
        first = false;
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(!first)
}
pub(super) fn tool_choice(
    doc: &Document,
    root: usize,
    client: &ClientTools,
    search: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let choice = doc.member(root, "tool_choice")?;
    let parallel = doc.member(root, "parallel_tool_calls")?;
    if choice.is_none() && parallel.is_none() {
        return Ok(());
    }
    e.bytes(b",\"tool_choice\":{\"type\":")?;
    let mut none = false;
    if let Some(choice) = choice {
        let object = matches!(doc.node(choice)?.value, Value::Object);
        if object && search && super::request_search::kind(doc, choice)? {
            e.bytes(br#""tool","name":"web_search""#)?;
        } else if object && use_client(doc, client, search)? {
            let (mode, names) = super::request_tools::choice(doc, choice, client, search)?;
            e.string(mode)?;
            if mode == "tool" {
                e.bytes(b",\"name\":")?;
                e.string(names[0].wire())?;
            }
        } else if object {
            e.string("tool")?;
            let function = super::request_schema::forced_function(doc, choice)?;
            super::member(doc, function, "name", e)?;
            super::request_encode::originals(doc, choice, e)?;
        } else {
            none = doc.string_is(choice, "none")?;
            e.string(if doc.string_is(choice, "required")? {
                "any"
            } else if none {
                "none"
            } else {
                "auto"
            })?;
            super::request_encode::originals(doc, choice, e)?;
        }
    } else {
        e.string("auto")?;
    }
    if let Some(parallel) = parallel {
        let Value::Bool(value) = doc.node(parallel)?.value else {
            return Err(Error::Schema);
        };
        // A choice of no tool takes no other member upstream.
        if !none {
            e.bytes(b",\"disable_parallel_tool_use\":")?;
            e.bytes(if value { b"false" } else { b"true" })?;
        }
    }
    e.bytes(b"}")?;
    Ok(())
}
