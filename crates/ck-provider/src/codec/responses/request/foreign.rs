//! What a Chat, Anthropic or Gemini request becomes on its way to Responses: hints without a
//! Responses form are left out, settings with one are translated, and content always goes on.
use super::super::is;
use crate::codec::{
    Error, Result,
    chat::request::strings::{Entry, Strings},
    document::{Document, Value},
    encode::Encoder,
    table::Table,
};

/// Whether another protocol's ingress read the request.
pub(super) fn request(doc: &Document) -> Result<bool> {
    let x = doc.required(doc.root(), "x_ck")?;
    Ok(!is(doc, x, "original_protocol", "responses")?)
}

/// Canonical root members Responses has no place for. The fence refuses the values of `n`,
/// `logprobs` and `modalities` that ask for an answer Responses cannot give.
const HINTS: [&str; 11] = [
    "n",
    "seed",
    "stop",
    "logit_bias",
    "frequency_penalty",
    "presence_penalty",
    "logprobs",
    "modalities",
    "audio",
    "prediction",
    "stream_options",
];

/// Whether root member `field` of another protocol's request has no Responses member of its own.
pub(super) fn left_out(doc: &Document, field: usize) -> Result<bool> {
    let name = doc.node(field)?.name.ok_or(Error::Schema)?;
    for hint in HINTS {
        if doc.name_is(name, hint)? {
            return Ok(true);
        }
    }
    if doc.name_is(name, "tools")? || doc.name_is(name, "tool_choice")? {
        // `none` stays without tools: a later step may add a hosted one.
        let none =
            matches!(doc.node(field)?.value, Value::String(_) | Value::Text(_)) && doc.string_is(field, "none")?;
        return Ok(!none && !callable(doc)?);
    }
    if doc.name_is(name, "service_tier")? {
        // Anthropic's opt-out of priority capacity.
        return doc.string_is(field, "standard_only");
    }
    Ok(doc.name_is(name, "response_format")? && crate::codec::chat::request::gemini::plain_text(doc, field)?)
}

/// Chat's `verbosity`, which Responses takes as a `text` option.
pub(super) fn verbosity(doc: &Document) -> Result<Option<usize>> {
    for entry in doc.origins(doc.root())? {
        if !is(doc, entry, "protocol", "chat")? {
            continue;
        }
        if let Value::String(pointer) = doc.node(doc.required(entry, "pointer")?)?.value
            && doc.name_is(doc.pointer_name(pointer)?, "verbosity")?
        {
            let value = doc.required(entry, "value")?;
            return Ok((!matches!(doc.node(value)?.value, Value::Null)).then_some(value));
        }
    }
    Ok(None)
}

/// The members of a Gemini `generationConfig` that have no canonical field.
pub(super) fn gemini_config(doc: &Document) -> Result<Option<usize>> {
    let mut node = doc.member(doc.root(), "x_ck")?;
    for name in ["provider_parameters", "gemini", "generationConfig"] {
        node = node.map(|n| doc.member(n, name)).transpose()?.flatten();
    }
    Ok(node.filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Object))))
}

/// Whether canonical tool `tool` is one the client runs; any other is a provider's hosted tool.
pub(super) fn client_tool(doc: &Document, tool: usize) -> Result<bool> {
    Ok(is(doc, tool, "type", "function")? || is(doc, tool, "type", "custom")?)
}

/// The Anthropic declaration of canonical tool `tool` when it is web search, the hosted tool that
/// Responses runs too.
pub(super) fn web_search(doc: &Document, tool: usize) -> Result<Option<usize>> {
    if client_tool(doc, tool)? {
        return Ok(None);
    }
    for entry in doc.origins(tool)? {
        if let Some(declaration) = doc.member(entry, "declaration")?
            && (is(doc, declaration, "type", "web_search_20250305")?
                || is(doc, declaration, "type", "web_search_20260209")?)
        {
            return Ok(Some(declaration));
        }
    }
    Ok(None)
}

pub(super) fn search_sources(doc: &Document, x: usize) -> Result<bool> {
    if is(doc, x, "original_protocol", "anthropic")? {
        if let Some(tools) = tools(doc)? {
            for tool in doc.children(tools)? {
                if web_search(doc, tool)?.is_some() {
                    return Ok(true);
                }
            }
        }
    } else if is(doc, x, "original_protocol", "gemini")?
        && let Some(tools) = doc.member(x, "tools")?
    {
        for group in doc.children(tools)? {
            for key in ["googleSearch", "google_search"] {
                if let Some(tool) = doc.member(group, key)?
                    && matches!(doc.node(tool)?.value, Value::Object)
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Responses omits the list of sources unless the client requests it.
pub(super) fn write_search_include(doc: &Document, include: Option<usize>, e: &mut Encoder<'_, '_>) -> Result<()> {
    const SOURCES: &str = "web_search_call.action.sources";
    e.bytes(b",\"include\":[")?;
    let mut comma = false;
    let mut sources = false;
    if let Some(include) = include
        && matches!(doc.node(include)?.value, Value::Array)
    {
        for value in doc.children(include)? {
            if matches!(doc.node(value)?.value, Value::String(_) | Value::Text(_)) && doc.string_is(value, SOURCES)? {
                if sources {
                    continue;
                }
                sources = true;
            }
            if comma {
                e.bytes(b",")?;
            }
            doc.write(value, e)?;
            comma = true;
        }
    }
    if !sources {
        if comma {
            e.bytes(b",")?;
        }
        e.string(SOURCES)?;
    }
    e.bytes(b"]")
}

/// Whether `choice` forces web search by its declared name.
pub(super) fn forces_web_search(doc: &Document, choice: usize) -> Result<bool> {
    if !is(doc, choice, "type", "function")? {
        return Ok(false);
    }
    let Some(chosen) = doc.member(choice, "function")? else {
        return Ok(false);
    };
    let name = doc.required(chosen, "name")?;
    for tool in tools(doc)?.map(|t| doc.children(t)).transpose()?.into_iter().flatten() {
        if let Some(declaration) = web_search(doc, tool)?
            && doc.equal_strings(doc.required(declaration, "name")?, name)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the destination runs canonical tool `tool`: any other is left out.
pub(super) fn runs(doc: &Document, tool: usize) -> Result<bool> {
    Ok(client_tool(doc, tool)? || web_search(doc, tool)?.is_some())
}

/// Gemini's calling mode that ingress left native, as VALIDATED or one beside an extra member:
/// the Responses mode, and the `allowedFunctionNames` that restrict the calls.
pub(super) fn calling_mode(doc: &Document) -> Result<Option<(&'static str, Option<usize>)>> {
    let mut node = doc.member(doc.root(), "x_ck")?;
    for name in ["provider_parameters", "gemini", "toolConfig", "functionCallingConfig"] {
        node = node
            .filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Object)))
            .map(|n| doc.member(n, name))
            .transpose()?
            .flatten();
    }
    let Some(calling) = node.filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Object))) else {
        return Ok(None);
    };
    let mode = if is(doc, calling, "mode", "NONE")? {
        return Ok(Some(("none", None)));
    } else if is(doc, calling, "mode", "ANY")? {
        "required"
    } else if is(doc, calling, "mode", "VALIDATED")? {
        "auto"
    } else {
        return Ok(None);
    };
    let names = match doc.member(calling, "allowedFunctionNames")? {
        Some(names) => match doc.node(names)?.value {
            Value::Null => None,
            Value::Array => doc.node(names)?.first.map(|_| names),
            _ => return Err(Error::Schema),
        },
        None => None,
    };
    Ok((names.is_some() || mode == "required").then_some((mode, names)))
}

fn callable(doc: &Document) -> Result<bool> {
    let Some(tools) = tools(doc)? else {
        return Ok(false);
    };
    for tool in doc.children(tools)? {
        if runs(doc, tool)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn tools(doc: &Document) -> Result<Option<usize>> {
    let tools = doc.member(doc.root(), "tools")?;
    Ok(tools.filter(|&tools| matches!(doc.node(tools).map(|n| n.value), Ok(Value::Array))))
}

/// The tool types a choice names. A declared name is indexed under its type's place here, and
/// web search, which a function choice may force by its declared name, under [`WEB_SEARCH`].
const CARRIERS: [&str; 2] = ["function", "custom"];
const WEB_SEARCH: usize = CARRIERS.len();

/// Refuses a tool choice that forces a hosted tool that is left out, or an undeclared one.
pub(super) fn check_choice(doc: &Document) -> Result<()> {
    let calling = calling_mode(doc)?;
    if matches!(calling, Some(("required", _))) && !callable(doc)? {
        return Err(Error::Unsupported);
    }
    let allowed = calling.and_then(|(_, allowed)| allowed);
    let mut choice = doc.member(doc.root(), "tool_choice")?;
    if let Some(node) = choice
        && !matches!(doc.node(node)?.value, Value::Object)
    {
        if !matches!(doc.node(node)?.value, Value::Null) && doc.string_is(node, "required")? && !callable(doc)? {
            return Err(Error::Unsupported);
        }
        choice = None;
    }
    // Most requests name no tool, and the index reads every declaration.
    if allowed.is_none() && choice.is_none() {
        return Ok(());
    }
    doc.with_table(|table| check_names(doc, &declarations(doc, table)?, allowed, choice))
}

/// The names a choice may give.
fn declarations<'t>(doc: &Document, table: &'t mut Table<Entry>) -> Result<Strings<'t>> {
    let mut names = Strings::new(table);
    for tool in tools(doc)?.map(|t| doc.children(t)).transpose()?.into_iter().flatten() {
        for (group, carrier) in CARRIERS.into_iter().enumerate() {
            if is(doc, tool, "type", carrier)?
                && let Some(holder) = doc.member(tool, carrier)?
                && let Some(name) = doc.member(holder, "name")?
            {
                names.push(doc, name, group, tool)?;
            }
        }
        if let Some(declaration) = web_search(doc, tool)?
            && let Some(name) = doc.member(declaration, "name")?
        {
            names.push(doc, name, WEB_SEARCH, tool)?;
        }
    }
    names.sort();
    Ok(names)
}

/// Checks the names a calling mode allows and those of an object `choice`.
fn check_names(doc: &Document, names: &Strings<'_>, allowed: Option<usize>, choice: Option<usize>) -> Result<()> {
    for name in allowed.map(|n| doc.children(n)).transpose()?.into_iter().flatten() {
        // Calling mode names are functions.
        if !declares(doc, names, 0, name)? {
            return Err(Error::Unsupported);
        }
    }
    let Some(choice) = choice else {
        return Ok(());
    };
    if let Some(allowed) = doc.member(choice, "allowed_tools")? {
        for tool in doc.children(doc.required(allowed, "tools")?)? {
            declared(doc, names, tool)?;
        }
        return Ok(());
    }
    declared(doc, names, choice)
}

/// Checks that `choice` names a declared function or custom tool.
fn declared(doc: &Document, names: &Strings<'_>, choice: usize) -> Result<()> {
    for (group, carrier) in CARRIERS.into_iter().enumerate() {
        let (true, Some(chosen)) = (is(doc, choice, "type", carrier)?, doc.member(choice, carrier)?) else {
            continue;
        };
        if declares(doc, names, group, doc.required(chosen, "name")?)? {
            return Ok(());
        }
    }
    // [`forces_web_search`], against the index.
    if is(doc, choice, "type", "function")?
        && let Some(chosen) = doc.member(choice, "function")?
        && declares(doc, names, WEB_SEARCH, doc.required(chosen, "name")?)?
    {
        return Ok(());
    }
    Err(Error::Unsupported)
}

/// Whether `group` of the declared names holds `name`.
fn declares(doc: &Document, names: &Strings<'_>, group: usize, name: usize) -> Result<bool> {
    Ok(names.find(doc, name, group, usize::MAX)?.next().transpose()?.is_some())
}

/// Whether member `field` of a function declaration has a Responses form: Anthropic's own tool
/// options, such as `eager_input_streaming`, have none.
pub(super) fn tool_member(doc: &Document, field: usize) -> Result<bool> {
    let x = doc.required(doc.root(), "x_ck")?;
    if !is(doc, x, "original_protocol", "anthropic")? {
        return Ok(true);
    }
    let name = doc.node(field)?.name.ok_or(Error::Schema)?;
    for known in ["name", "description", "parameters", "strict"] {
        if doc.name_is(name, known)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Writes the text of an Anthropic document that `input_file` has no member for, each as an
/// `input_text` part: its `title` and `context`, followed by a comma, and a plain-text source,
/// which is the whole document. Returns whether that finished `part`.
pub(super) fn write_document_text(doc: &Document, part: usize, e: &mut Encoder<'_, '_>) -> Result<bool> {
    let x = doc.required(doc.root(), "x_ck")?;
    if !is(doc, x, "original_protocol", "anthropic")? {
        return Ok(false);
    }
    let original = doc.required(x, "original")?;
    for entry in doc.origins(part)? {
        if doc.node(entry)?.parent != Some(original) {
            continue;
        }
        let Value::String(pointer) = doc.node(doc.required(entry, "pointer")?)?.value else {
            return Err(Error::Schema);
        };
        let name = doc.pointer_name(pointer)?;
        let value = doc.required(entry, "value")?;
        if (doc.name_is(name, "title")? || doc.name_is(name, "context")?)
            && !matches!(doc.node(value)?.value, Value::Null)
        {
            write_text(doc, value, e)?;
            e.bytes(b",")?;
        }
    }
    let source = doc.required(part, "source")?;
    if doc.member(source, "anthropic_text")?.is_none() {
        return Ok(false);
    }
    write_text(doc, doc.required(source, "ref")?, e)?;
    Ok(true)
}

fn write_text(doc: &Document, text: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"type\":\"input_text\",\"text\":")?;
    doc.write(text, e)?;
    e.bytes(b"}")
}
