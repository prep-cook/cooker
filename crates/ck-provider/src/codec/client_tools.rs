//! A Responses client's tools as plain functions, for a destination without `namespace` and
//! freeform tools. Each function inside a namespace gets a name of its own that Chat, Anthropic
//! and Gemini all accept; a custom tool becomes a function with one string parameter, `input`.
//! The same table names the calls in the history and turns an answer's calls back into the
//! client's.

use crate::codec::document::{Document, Value};
use crate::codec::encode::Encoder;
use crate::codec::{Error, Result};
use crate::json as gj;
use crate::xlate::apply_patch::{self, InputDecoder};

const NAME_LIMIT: usize = 64;

/// The parameters of a custom tool other than `apply_patch`.
const INPUT_PARAMETERS: &str = r#"{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}"#;

/// One tool the client declared, and the function name the destination knows it by.
pub(crate) struct ClientTool {
    pub wire: String,
    pub name: String,
    /// Empty for a tool outside a namespace.
    pub namespace: String,
    pub custom: bool,
    /// The object holding `name`, `description` and `parameters`.
    declaration: usize,
}

/// The function tools of a Responses client in declaration order; empty for another client.
#[derive(Default)]
pub(crate) struct ClientTools {
    tools: Vec<ClientTool>,
}

impl ClientTools {
    pub(crate) fn of(doc: &Document) -> Result<Self> {
        let mut this = Self::default();
        if !from_responses(doc)? {
            return Ok(this);
        }
        for tool in declared(doc)? {
            this.collect(doc, tool, "")?;
        }
        for message in doc.children(doc.required(doc.root(), "messages")?)? {
            let Some(item) = opaque_item(doc, message)? else {
                continue;
            };
            if kind_is(doc, item, "additional_tools")?
                && let Some(tools) = doc.member(item, "tools")?
            {
                for tool in doc.children(tools)? {
                    this.collect(doc, tool, "")?;
                }
            }
        }
        this.name();
        Ok(this)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &ClientTool> {
        self.tools.iter()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// The tool a call of the function `wire` stands for.
    pub(crate) fn by_wire(&self, wire: &str) -> Option<&ClientTool> {
        self.tools.iter().find(|tool| tool.wire == wire)
    }

    pub(crate) fn declared(&self, namespace: &str, name: &str) -> Option<&ClientTool> {
        self.tools
            .iter()
            .find(|tool| tool.namespace == namespace && tool.name == name)
    }

    /// The function name of a call in the history, whose tool may no longer be declared.
    pub(crate) fn wire(&self, namespace: &str, name: &str) -> String {
        match self.declared(namespace, name) {
            Some(tool) => tool.wire.clone(),
            None if namespace.is_empty() => name.to_owned(),
            None => self.unused(&qualified(namespace, name)),
        }
    }

    /// Adds a declaration, or a namespace's; hosted tools have no function form. A repeated
    /// declaration counts once.
    fn collect(&mut self, doc: &Document, tool: usize, namespace: &str) -> Result<()> {
        let custom = kind_is(doc, tool, "custom")?;
        if kind_is(doc, tool, "namespace")? {
            let own = text(doc, doc.required(tool, "name")?)?;
            let tools = match doc.member(tool, "tools")? {
                None => doc.member(tool, "children")?,
                tools => tools,
            };
            if let Some(tools) = tools {
                for tool in doc.children(tools)? {
                    self.collect(doc, tool, &own)?;
                }
            }
            return Ok(());
        }
        if !custom && !kind_is(doc, tool, "function")? {
            return Ok(());
        }
        let declaration = doc.member(tool, "function")?.unwrap_or(tool);
        let name = text(doc, doc.required(declaration, "name")?)?;
        if self.declared(namespace, &name).is_none() {
            self.tools.push(ClientTool {
                wire: String::new(),
                name,
                namespace: namespace.to_owned(),
                custom,
                declaration,
            });
        }
        Ok(())
    }

    /// Tools outside a namespace keep their names; the others get unused ones.
    fn name(&mut self) {
        for tool in self.tools.iter_mut().filter(|tool| tool.namespace.is_empty()) {
            tool.wire.clone_from(&tool.name);
        }
        for index in 0..self.tools.len() {
            if !self.tools[index].namespace.is_empty() {
                let wanted = qualified(&self.tools[index].namespace, &self.tools[index].name);
                self.tools[index].wire = self.unused(&wanted);
            }
        }
    }

    /// `wanted`, with a number behind it when another tool has the name.
    fn unused(&self, wanted: &str) -> String {
        let mut name = valid(wanted, "");
        let mut number = 1;
        while self.by_wire(&name).is_some() {
            number += 1;
            name = valid(wanted, &format!("_{number}"));
        }
        name
    }
}

impl ClientTool {
    /// Writes `"name":...,"description":...,"<schema>":{...}`, without braces.
    pub(crate) fn write(&self, doc: &Document, schema: &str, e: &mut Encoder<'_, '_>) -> Result<()> {
        e.bytes(b"\"name\":")?;
        e.string(&self.wire)?;
        let patch = self.custom && self.name == "apply_patch";
        if patch {
            e.bytes(b",\"description\":")?;
            e.string(&patch_description(doc, self.declaration)?)?;
        } else if let Some(description) = doc.member(self.declaration, "description")? {
            e.bytes(b",\"description\":")?;
            doc.write(description, e)?;
        }
        e.bytes(b",")?;
        e.string(schema)?;
        e.bytes(b":")?;
        if patch {
            e.bytes(apply_patch::PARAMETERS.as_bytes())
        } else if self.custom {
            e.bytes(INPUT_PARAMETERS.as_bytes())
        } else if let Some(parameters) = self.parameters(doc)? {
            doc.write(parameters, e)
        } else {
            e.bytes(b"{\"type\":\"object\",\"properties\":{}}")
        }
    }

    /// The declaration's `strict`, which a custom tool has not.
    pub(crate) fn strict(&self, doc: &Document) -> Result<Option<usize>> {
        if self.custom {
            return Ok(None);
        }
        doc.member(self.declaration, "strict")
    }

    fn parameters(&self, doc: &Document) -> Result<Option<usize>> {
        Ok(doc
            .member(self.declaration, "parameters")?
            .filter(|&node| matches!(doc.node(node).map(|n| n.value), Ok(Value::Object))))
    }
}

/// The freeform input inside a custom tool's streamed `{"input":"..."}` arguments. Arguments of
/// another shape are the input as they are.
#[derive(Default)]
pub(crate) struct CustomInput {
    decoder: InputDecoder,
    /// The arguments so far, until some input was read from them.
    raw: String,
    sent: usize,
    state: InputState,
}

#[derive(Default, PartialEq)]
enum InputState {
    #[default]
    Reading,
    Plain,
    Ended,
}

impl CustomInput {
    /// The input text `fragment` adds.
    pub(crate) fn push(&mut self, fragment: &str) -> String {
        match self.state {
            InputState::Plain => return fragment.to_owned(),
            InputState::Ended => return String::new(),
            InputState::Reading => {}
        }
        let failed = self.decoder.push(fragment.as_bytes()).is_err();
        let text = self.decoder.input()[self.sent..].to_owned();
        self.sent += text.len();
        if self.sent == 0 {
            self.raw.push_str(fragment);
        } else {
            self.raw = String::new();
        }
        if !failed {
            return text;
        }
        if self.sent == 0 {
            self.state = InputState::Plain;
            return std::mem::take(&mut self.raw);
        }
        self.state = InputState::Ended;
        text
    }
}

/// The Responses item a message holds as it came because it has no canonical form.
pub(crate) fn opaque_item(doc: &Document, message: usize) -> Result<Option<usize>> {
    let Some(content) = doc.member(message, "content")? else {
        return Ok(None);
    };
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(None);
    }
    let Some(part) = doc.node(content)?.first else {
        return Ok(None);
    };
    if !kind_is(doc, part, "opaque")? || !doc.string_is(doc.required(part, "protocol")?, "responses")? {
        return Ok(None);
    }
    doc.required(part, "value").map(Some)
}

pub(crate) fn from_responses(doc: &Document) -> Result<bool> {
    match doc.member(doc.required(doc.root(), "x_ck")?, "original_protocol")? {
        Some(protocol) => doc.string_is(protocol, "responses"),
        None => Ok(false),
    }
}

/// The declarations of `tools` in the client's order: the functions stayed there, the others
/// moved to `x_ck.tools` with a pointer to their place.
fn declared(doc: &Document) -> Result<Vec<usize>> {
    let root = doc.root();
    let mut placed = Vec::new();
    if let Some(entries) = doc.member(doc.required(root, "x_ck")?, "tools")? {
        for entry in doc.children(entries)? {
            let pointer = text(doc, doc.required(entry, "pointer")?)?;
            let place = pointer
                .strip_prefix("/tools/")
                .and_then(|place| place.parse::<usize>().ok())
                .ok_or(Error::Schema)?;
            placed.push((place, doc.required(entry, "declaration")?));
        }
    }
    let mut natives = placed.into_iter().peekable();
    let mut out = Vec::new();
    if let Some(tools) = doc.member(root, "tools")?
        && matches!(doc.node(tools)?.value, Value::Array)
    {
        for tool in doc.children(tools)? {
            while let Some((_, native)) = natives.next_if(|&(place, _)| place <= out.len()) {
                out.push(native);
            }
            out.push(tool);
        }
    }
    out.extend(natives.map(|(_, native)| native));
    Ok(out)
}

/// `namespace__name`, or `name` alone when it says as much already.
fn qualified(namespace: &str, name: &str) -> String {
    let prefix = if namespace.ends_with("__") {
        namespace.to_owned()
    } else {
        format!("{namespace}__")
    };
    if name.starts_with("mcp__") || name.starts_with(&prefix) {
        name.to_owned()
    } else {
        prefix + name
    }
}

/// `name` and `suffix` in the characters and length every destination takes. A long name keeps
/// its end, where the tool's own name is.
fn valid(name: &str, suffix: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    let room = NAME_LIMIT - suffix.len();
    if out.len() > room {
        out = format!("_{}", &out[out.len() - (room - 1)..]);
    } else if !out.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        out = format!("_{}", &out[(out.len() + 1).saturating_sub(room)..]);
    }
    out + suffix
}

fn patch_description(doc: &Document, declaration: usize) -> Result<String> {
    let mut tool = b"{}".to_vec();
    if let Some(description) = doc.member(declaration, "description")? {
        gj::set_str(&mut tool, "description", text(doc, description)?);
    }
    if let Some(format) = doc.member(declaration, "format")?
        && let Some(grammar) = doc.member(format, "definition")?
    {
        gj::set_str(&mut tool, "format.definition", text(doc, grammar)?);
    }
    String::from_utf8(apply_patch::description(&gj::parse(&tool))).map_err(|_| Error::Utf8)
}

pub(crate) fn kind_is(doc: &Document, object: usize, kind: &str) -> Result<bool> {
    if !matches!(doc.node(object)?.value, Value::Object) {
        return Ok(false);
    }
    match doc.member(object, "type")? {
        Some(value) => doc.string_is(value, kind),
        None => Ok(false),
    }
}

pub(crate) fn text(doc: &Document, node: usize) -> Result<String> {
    crate::boundary::string(doc, node)?;
    let mut chars = doc.chars(node)?;
    let mut text = String::new();
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(text)
}

#[cfg(test)]
#[path = "client_tools_tests.rs"]
mod tests;
