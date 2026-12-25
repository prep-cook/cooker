//! Another protocol's tools and tool choice as Chat takes them. A hosted tool, such as
//! `web_search`, has no Chat form and is left out; forcing one is refused.
use super::super::request_controls;
use super::super::request_schema::only;
use super::*;
use crate::codec::client_tools::{ClientTools, kind_is, text};

/// The function tools a request declares.
pub(super) struct Tools {
    /// A Responses client's tools; empty for any other client.
    pub client: ClientTools,
    responses: bool,
    declared: bool,
}

/// A Responses client's tool choice.
enum Choice {
    /// `auto`, `none` or `required`, or an allowed list no function is left in.
    Mode(&'static str),
    Function(String),
    Allowed(&'static str, Vec<String>),
}

impl Tools {
    pub fn of(doc: &Document) -> Result<Self> {
        let client = ClientTools::of(doc)?;
        let mut declared = !client.is_empty();
        if let Some(tools) = doc.member(doc.root(), "tools")?
            && matches!(doc.node(tools)?.value, Value::Array)
        {
            for tool in doc.children(tools)? {
                declared |= kind_is(doc, tool, "function")? || kind_is(doc, tool, "custom")?;
            }
        }
        Ok(Self {
            client,
            responses: crate::codec::client_tools::from_responses(doc)?,
            declared,
        })
    }

    /// Whether the root member `name` goes out only beside tools this request has not.
    pub fn omits(&self, name: &str) -> bool {
        !self.declared && matches!(name, "tools" | "tool_choice" | "parallel_tool_calls")
    }

    /// Refuses a choice that forces a tool Chat cannot offer.
    pub fn check(&self, doc: &Document) -> Result<()> {
        if self.responses
            && let Some(choice) = doc.member(doc.root(), "tool_choice")?
            && !matches!(doc.node(choice)?.value, Value::Null)
        {
            self.choice(doc, choice)?;
        }
        if forced_hosted(doc)?.is_some() {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    /// Writes the value of `tools`.
    pub fn write(&self, doc: &Document, tools: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
        e.bytes(b"[")?;
        if self.responses {
            for (i, tool) in self.client.iter().enumerate() {
                e.bytes(if i == 0 { b"" } else { b"," })?;
                e.bytes(b"{\"type\":\"function\",\"function\":{")?;
                tool.write(doc, "parameters", e)?;
                if let Some(strict) = tool.strict(doc)? {
                    e.bytes(b",\"strict\":")?;
                    doc.write(strict, e)?;
                }
                e.bytes(b"}}")?;
            }
            return e.bytes(b"]");
        }
        let gemini = json_schema::from_gemini(doc)?;
        let mut first = true;
        for tool in doc.children(tools)? {
            if !kind_is(doc, tool, "function")? && !kind_is(doc, tool, "custom")? {
                continue;
            }
            e.bytes(if first { b"" } else { b"," })?;
            first = false;
            if gemini {
                e.bytes(b"{\"type\":\"function\",\"function\":{")?;
                json_schema::write_function(doc, doc.required(tool, "function")?, ("parameters", None), e)?;
                e.bytes(b"}}")?;
            } else {
                request_controls::write(doc, tool, e)?;
            }
        }
        e.bytes(b"]")
    }

    /// Writes the value of `tool_choice`.
    pub fn write_choice(&self, doc: &Document, choice: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
        if !self.responses || matches!(doc.node(choice)?.value, Value::Null) {
            return request_controls::write(doc, choice, e);
        }
        let function = |name: &str, e: &mut Encoder<'_, '_>| {
            e.bytes(b"{\"type\":\"function\",\"function\":{\"name\":")?;
            e.string(name)?;
            e.bytes(b"}}")
        };
        match self.choice(doc, choice)? {
            Choice::Mode(mode) => e.string(mode),
            Choice::Function(name) => function(&name, e),
            Choice::Allowed(mode, names) => {
                e.bytes(b"{\"type\":\"allowed_tools\",\"allowed_tools\":{\"mode\":")?;
                e.string(mode)?;
                e.bytes(b",\"tools\":[")?;
                for (i, name) in names.iter().enumerate() {
                    e.bytes(if i == 0 { b"" } else { b"," })?;
                    function(name, e)?;
                }
                e.bytes(b"]}}")
            }
        }
    }

    fn choice(&self, doc: &Document, choice: usize) -> Result<Choice> {
        if !matches!(doc.node(choice)?.value, Value::Object) {
            return mode(doc, choice, &["auto", "none", "required"]).map(Choice::Mode);
        }
        if !kind_is(doc, choice, "allowed_tools")? {
            return Ok(Choice::Function(self.chosen(doc, choice)?.ok_or(Error::Unsupported)?));
        }
        only(doc, choice, &["type", "mode", "tools"])?;
        let mode = mode(doc, doc.required(choice, "mode")?, &["auto", "required"])?;
        let list = doc.required(choice, "tools")?;
        require_array(doc, list)?;
        let mut names = Vec::new();
        for tool in doc.children(list)? {
            only(doc, tool, &["type", "name", "namespace"])?;
            names.extend(self.chosen(doc, tool)?);
        }
        match (names.is_empty(), mode) {
            (false, mode) => Ok(Choice::Allowed(mode, names)),
            (true, "auto") => Ok(Choice::Mode("none")),
            (true, _) => Err(Error::Unsupported),
        }
    }

    /// The function name of the declared tool `choice` names, or `None` for a hosted tool.
    fn chosen(&self, doc: &Document, choice: usize) -> Result<Option<String>> {
        if !kind_is(doc, choice, "function")? && !kind_is(doc, choice, "custom")? {
            require_string(doc, doc.required(choice, "type")?)?;
            return Ok(None);
        }
        let holder = doc.member(choice, "function")?.unwrap_or(choice);
        let name = text(doc, doc.required(holder, "name")?)?;
        let namespace = match doc.member(choice, "namespace")? {
            Some(namespace) => text(doc, namespace)?,
            None => String::new(),
        };
        let tool = self.client.declared(&namespace, &name).ok_or(Error::Schema)?;
        Ok(Some(tool.wire.clone()))
    }
}

fn mode(doc: &Document, node: usize, modes: &[&'static str]) -> Result<&'static str> {
    require_string(doc, node)?;
    for mode in modes {
        if doc.string_is(node, mode)? {
            return Ok(mode);
        }
    }
    Err(Error::Unsupported)
}

/// The hosted tool a request forces: the one its choice names, or the first declared one when
/// a tool is required and no function is there to call.
pub fn forced_hosted(doc: &Document) -> Result<Option<String>> {
    if request_controls::from_chat(doc)? {
        return Ok(None);
    }
    let Some(choice) = doc.member(doc.root(), "tool_choice")? else {
        return Ok(None);
    };
    let kind = match doc.node(choice)?.value {
        Value::Object => {
            let kind = text(doc, doc.required(choice, "type")?)?;
            return Ok((!matches!(kind.as_str(), "function" | "custom" | "allowed_tools")).then_some(kind));
        }
        Value::Null => return Ok(None),
        _ => text(doc, choice)?,
    };
    if kind != "required" || Tools::of(doc)?.declared {
        return Ok(None);
    }
    let Some(entries) = doc.member(doc.required(doc.root(), "x_ck")?, "tools")? else {
        return Ok(None);
    };
    let Some(entry) = doc.node(entries)?.first else {
        return Ok(None);
    };
    // A Gemini hosted tool is its group's member; the others declare a `type`.
    let declaration = doc.member(entry, "declaration")?.unwrap_or(entry);
    if let Some(kind) = doc.member(declaration, "type")? {
        return text(doc, kind).map(Some);
    }
    let mut name = String::new();
    if let Some(member) = doc.node(declaration)?.first {
        let mut chars = doc.name_chars(doc.node(member)?.name.ok_or(Error::Schema)?)?;
        while let Some(c) = chars.next_scalar()? {
            name.push(c);
        }
    }
    Ok(Some(name))
}
