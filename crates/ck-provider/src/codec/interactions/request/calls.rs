use super::{
    Ctx, Source, blank, declarations, empty,
    input::{Part, media, part_kind},
    is_lower, node_bytes, quoted, str_is, string_like,
};
use crate::boundary::is;
use crate::codec::{
    Result,
    chat::request::strings::{Entry, RepeatedNames, Strings},
    document::{Document, Value},
    encode::Encoder,
    table::Table,
};
use std::collections::{HashMap, HashSet};

/// Writes a tool name, with the Antigravity sandbox rename when it applies.
pub(super) fn tool_name(ctx: &Ctx<'_>, name: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    if ctx.antigravity && antigravity_collides(doc, name)? {
        e.bytes(b"\"external_")?;
        doc.write_contents(name, e)?;
        return e.bytes(b"\"");
    }
    quoted(doc, name, e)
}

fn qualified_name(ctx: &Ctx<'_>, name: usize, namespace: Option<usize>, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(namespace) = namespace.filter(|_| ctx.responses) {
        let name = node_bytes(ctx.doc, name)?;
        let namespace = node_bytes(ctx.doc, namespace)?;
        let qualified = crate::xlate::claude_responses::qualify_namespace_name(&namespace, &name);
        e.string(&declarations::wire_name(
            declarations::utf8(&qualified)?,
            ctx.antigravity,
        ))
    } else {
        tool_name(ctx, name, e)
    }
}

/// `antigravityIntrinsicBase`: the name without every leading `external_` is a sandbox tool.
fn antigravity_collides(doc: &Document, name: usize) -> Result<bool> {
    let mut text = String::new();
    let mut chars = doc.chars(name)?;
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
        if text.len() > 64 {
            return Ok(false);
        }
    }
    let mut base = text.as_str();
    while let Some(rest) = base.strip_prefix("external_") {
        base = rest;
    }
    Ok(matches!(base, "read_file" | "write_file" | "execute_code"))
}

/// What a message is written against, read once: searching the history or a turn for each call
/// and result grows with the square of the request.
pub(super) struct History<'t> {
    /// The function of every named call, by the call's id.
    calls: Strings<'t>,
    messages: HashMap<usize, Before>,
    /// The calls and parts whose recorded Gemini part has a made-up id.
    synthetic: HashSet<usize>,
}

/// What stands before one message: how many of `calls`, and the last message that is no system
/// one.
#[derive(Clone, Copy, Default)]
struct Before {
    calls: usize,
    previous: Option<usize>,
}

impl<'t> History<'t> {
    pub(super) fn read(doc: &Document, table: &'t mut Table<Entry>) -> Result<Self> {
        let mut history = Self {
            calls: Strings::new(table),
            messages: HashMap::new(),
            synthetic: HashSet::new(),
        };
        let mut previous = None;
        for message in doc.children(doc.required(doc.root(), "messages")?)? {
            let calls = history.calls.len();
            history.messages.insert(message, Before { calls, previous });
            history.read_synthetic(doc, message)?;
            history.read_calls(doc, message)?;
            if !is(doc, message, "role", "system")? {
                previous = Some(message);
            }
        }
        history.calls.sort();
        Ok(history)
    }

    fn read_synthetic(&mut self, doc: &Document, message: usize) -> Result<()> {
        let Some(order) = crate::codec::gemini::origin(doc, message, "parts")? else {
            return Ok(());
        };
        // A node's first recorded entry decides.
        let mut seen = HashSet::new();
        for entry in doc.children(doc.required(order, "parts")?)? {
            if let Some((node, _)) = doc.origin(entry)?
                && seen.insert(node)
                && doc.member(entry, "synthetic_id")?.is_some()
            {
                self.synthetic.insert(node);
            }
        }
        Ok(())
    }

    fn read_calls(&mut self, doc: &Document, message: usize) -> Result<()> {
        let Some(calls) = doc.member(message, "tool_calls")? else {
            return Ok(());
        };
        if !matches!(doc.node(calls)?.value, Value::Array) {
            return Ok(());
        }
        for call in doc.children(calls)? {
            if let (Some(id), Some(function)) = (doc.member(call, "id")?, doc.member(call, "function")?)
                && string_like(doc, id)?
                && let Some(name) = doc.member(function, "name")?
                && string_like(doc, name)?
                && !empty(doc, name)?
            {
                self.calls.push(doc, id, 0, function)?;
            }
        }
        Ok(())
    }

    /// The function of the last history call before `message` that `id` answers.
    fn called(&self, doc: &Document, message: usize, id: usize) -> Result<Option<usize>> {
        let before = self.messages.get(&message).map_or(0, |before| before.calls);
        let found = self.calls.find(doc, id, 0, before)?.next_back().transpose()?;
        Ok(found.map(|(_, function)| function))
    }

    /// The last message before `message` that is no system one.
    pub(super) fn previous(&self, message: usize) -> Option<usize> {
        self.messages.get(&message).and_then(|before| before.previous)
    }
}

/// `{"type":"function_call","name":...,"arguments":...,"id":...}`.
pub(super) fn function_call(ctx: &Ctx<'_>, call: usize, function: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    e.bytes(b"{\"type\":\"function_call\",\"name\":")?;
    match doc.member(function, "name")? {
        Some(name) if string_like(doc, name)? => qualified_name(ctx, name, doc.member(function, "namespace")?, e)?,
        _ => e.bytes(b"\"\"")?,
    }
    e.bytes(b",\"arguments\":")?;
    match doc.member(function, "arguments")? {
        Some(arguments) if ctx.responses && is(doc, call, "type", "custom")? => {
            e.bytes(b"{\"input\":")?;
            doc.write(arguments, e)?;
            e.bytes(b"}")?;
        }
        Some(arguments) => doc.write(arguments, e)?,
        None => e.bytes(b"{}")?,
    }
    let id = match doc.member(call, "id")? {
        Some(id) if string_like(doc, id)? && !empty(doc, id)? && !ctx.history.synthetic.contains(&call) => Some(id),
        // A Gemini call's `call_id` (the pair's fallback for `id`) stays in the function.
        _ if ctx.src == Source::Gemini => doc.member(function, "call_id")?,
        _ => None,
    };
    if let Some(id) = id {
        e.bytes(if ctx.src == Source::Gemini || ctx.responses {
            b",\"call_id\":"
        } else {
            b",\"id\":"
        })?;
        quoted(doc, id, e)?;
    }
    e.bytes(b"}")
}

/// Refuses a request whose results would repeat too many bytes of the names that only their
/// calls give.
pub(super) fn check_names(doc: &Document) -> Result<()> {
    let responses = declarations::from_responses(doc)?;
    doc.with_table(|table| {
        let history = History::read(doc, table)?;
        let mut names = RepeatedNames::default();
        let mut count = |message, result| -> Result<()> {
            if let Some(id) = result_id(doc, result)?
                && let Some(function) = history.called(doc, message, id)?
            {
                names.add(doc, function)?;
            }
            Ok(())
        };
        for message in doc.children(doc.required(doc.root(), "messages")?)? {
            if is(doc, message, "role", "tool")? || is(doc, message, "role", "function")? {
                if message_name(doc, message, responses)?.is_none() {
                    count(message, message)?;
                }
            } else if let Some(content) = doc.member(message, "content")?
                && matches!(doc.node(content)?.value, Value::Array)
            {
                for part in doc.children(content)? {
                    let kind = doc.member(part, "type")?;
                    if kind.map_or(Ok(false), |kind| str_is(doc, kind, "tool_result"))?
                        && part_name(doc, part)?.is_none()
                    {
                        count(message, part)?;
                    }
                }
            }
        }
        Ok(())
    })
}

/// The call that a `tool` message or a `tool_result` part answers.
fn result_id(doc: &Document, result: usize) -> Result<Option<usize>> {
    Ok(doc
        .member(result, "tool_call_id")?
        .filter(|&n| string_like(doc, n).unwrap_or(false) && !empty(doc, n).unwrap_or(true)))
}

/// The function name a `tool` message states itself.
fn message_name(doc: &Document, message: usize, responses: bool) -> Result<Option<usize>> {
    match doc.member(message, "name")? {
        Some(name) if string_like(doc, name)? && !empty(doc, name)? && !(responses && str_is(doc, name, "custom")?) => {
            Ok(Some(name))
        }
        _ => Ok(None),
    }
}

/// The function name a Gemini client's `functionResponse` states.
fn part_name(doc: &Document, part: usize) -> Result<Option<usize>> {
    match doc.member(part, "result")? {
        Some(result) => doc.member(result, "name"),
        None => Ok(None),
    }
}

/// A Chat `tool` message: `{"type":"function_result","result":...,"call_id":...,"name":...}`.
pub(super) fn tool_message(ctx: &Ctx<'_>, message: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    e.bytes(b"{\"type\":\"function_result\",\"result\":")?;
    match doc.member(message, "content")? {
        Some(content) => doc.write(content, e)?,
        None => e.bytes(b"\"\"")?,
    }
    let id = result_id(doc, message)?;
    if let Some(id) = id {
        e.bytes(b",\"call_id\":")?;
        doc.write(id, e)?;
    }
    if let Some(name) = message_name(doc, message, ctx.responses)? {
        e.bytes(b",\"name\":")?;
        qualified_name(ctx, name, doc.member(message, "namespace")?, e)?;
    } else if let Some(id) = id
        && let Some(function) = ctx.history.called(doc, message, id)?
    {
        e.bytes(b",\"name\":")?;
        qualified_name(
            ctx,
            doc.required(function, "name")?,
            doc.member(function, "namespace")?,
            e,
        )?;
    }
    e.bytes(b"}")
}

/// A `tool_result` part (Claude and Gemini clients): `call_id` and the inferred `name`, the
/// result (a Gemini `functionResponse.response`, a string, or the converted parts) and
/// `is_error`.
pub(super) fn result_part(ctx: &Ctx<'_>, message: usize, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    e.bytes(b"{\"type\":\"function_result\"")?;
    let id = result_id(doc, part)?;
    let gemini = doc.member(part, "result")?;
    let call_id = match id {
        Some(id) if !ctx.history.synthetic.contains(&part) => Some(id),
        _ => gemini.map(|r| doc.member(r, "call_id")).transpose()?.flatten(),
    };
    if let Some(id) = call_id {
        e.bytes(b",\"call_id\":")?;
        quoted(doc, id, e)?;
    }
    let name = match part_name(doc, part)? {
        Some(n) => Some(n),
        None => match id {
            Some(id) => ctx
                .history
                .called(doc, message, id)?
                .map(|f| doc.required(f, "name"))
                .transpose()?,
            None => None,
        },
    };
    if let Some(name) = name {
        e.bytes(b",\"name\":")?;
        tool_name(ctx, name, e)?;
    }
    if let Some(error) = doc.member(part, "is_error")?
        && matches!(doc.node(error)?.value, Value::Bool(true))
    {
        e.bytes(b",\"is_error\":true")?;
    }
    e.bytes(b",\"result\":")?;
    if let Some(result) = gemini {
        match doc.member(result, "response")? {
            Some(response) => doc.write(response, e)?,
            None => e.bytes(b"{}")?,
        }
    } else {
        match doc.member(part, "content")? {
            Some(content) if string_like(doc, content)? => doc.write(content, e)?,
            Some(content)
                if string_shape(doc, part)?
                    && let Some(text) = first_text(doc, content)? =>
            {
                quoted(doc, text, e)?;
            }
            Some(content) if matches!(doc.node(content)?.value, Value::Array) => {
                e.bytes(b"[")?;
                let mut first = true;
                for item in doc.children(content)? {
                    let kind = part_kind(doc, item)?;
                    if !matches!(kind, Part::Text | Part::Media) {
                        continue;
                    }
                    if !first {
                        e.bytes(b",")?;
                    }
                    first = false;
                    if kind == Part::Text {
                        e.bytes(b"{\"type\":\"text\",\"text\":")?;
                        quoted(doc, doc.required(item, "text")?, e)?;
                        e.bytes(b"}")?;
                    } else {
                        media(ctx, item, e)?;
                    }
                }
                e.bytes(b"]")?;
            }
            Some(content) => doc.write(content, e)?,
            None => e.bytes(b"\"\"")?,
        }
    }
    e.bytes(b"}")
}

/// Whether a Claude tool result's content was a string (the ingress keeps the shape).
fn string_shape(doc: &Document, part: usize) -> Result<bool> {
    for entry in doc.origins(part)? {
        if is(doc, entry, "protocol", "anthropic")?
            && is(doc, entry, "pointer", "/content_shape")?
            && is(doc, entry, "value", "string")?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn first_text(doc: &Document, content: usize) -> Result<Option<usize>> {
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(None);
    }
    for part in doc.children(content)? {
        if is(doc, part, "type", "text")? {
            return doc.member(part, "text");
        }
    }
    Ok(None)
}

/// `tools`: function declarations as `{"type":"function","name","description","parameters"}`
/// and a Gemini client's built-in tools as `{"type":kind, kind: config}`; absent when empty.
pub(super) fn tools(ctx: &Ctx<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let root = doc.root();
    let mut first = true;
    let mut open = |e: &mut Encoder<'_, '_>| -> Result<()> {
        e.bytes(if first { b",\"tools\":[" } else { b"," })?;
        first = false;
        Ok(())
    };
    if ctx.src == Source::Gemini {
        gemini_tools(doc, root, e, &mut open)?;
    }
    if let Some(list) = doc.member(root, "tools")?
        && matches!(doc.node(list)?.value, Value::Array)
    {
        for tool in doc.children(list)? {
            if let Some(kind) = doc.member(tool, "type")?
                && !blank(doc, kind)?
                && !is_lower(doc, tool, "type", "function")?
            {
                continue;
            }
            let function = doc.member(tool, "function")?;
            let field = |key: &str| -> Result<Option<usize>> {
                match function {
                    Some(f) => match doc.member(f, key)? {
                        Some(n) => Ok(Some(n)),
                        None => doc.member(tool, key),
                    },
                    None => doc.member(tool, key),
                }
            };
            let Some(name) = field("name")?.filter(|&n| string_like(doc, n).unwrap_or(false)) else {
                continue;
            };
            if blank(doc, name)? {
                continue;
            }
            open(e)?;
            e.bytes(b"{\"type\":\"function\",\"name\":")?;
            tool_name(ctx, name, e)?;
            if let Some(description) = field("description")? {
                e.bytes(b",\"description\":")?;
                quoted(doc, description, e)?;
            }
            let parameters = match field("parameters")? {
                Some(p) => Some(p),
                None if ctx.src == Source::Gemini => field("parametersJsonSchema")?,
                None => None,
            };
            match parameters {
                Some(parameters) => {
                    e.bytes(b",\"parameters\":")?;
                    doc.write(parameters, e)?;
                }
                None if ctx.src == Source::Anthropic => e.bytes(b",\"parameters\":{}")?,
                None => {}
            }
            e.bytes(b"}")?;
        }
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(())
}

fn gemini_tools(
    doc: &Document,
    root: usize,
    e: &mut Encoder<'_, '_>,
    open: &mut impl FnMut(&mut Encoder<'_, '_>) -> Result<()>,
) -> Result<()> {
    if let Some(x) = doc.member(root, "x_ck")?
        && let Some(native) = doc.member(x, "tools")?
        && matches!(doc.node(native)?.value, Value::Array)
    {
        for tool in doc.children(native)? {
            for (camel, snake) in [
                ("urlContext", "url_context"),
                ("codeExecution", "code_execution"),
                ("googleSearch", "google_search"),
            ] {
                let value = match doc.member(tool, camel)? {
                    Some(v) => Some(v),
                    None => doc.member(tool, snake)?,
                };
                if let Some(value) = value {
                    open(e)?;
                    e.bytes(b"{\"type\":")?;
                    e.string(snake)?;
                    if matches!(doc.node(value)?.value, Value::Object) && doc.children(value)?.next().is_some() {
                        e.bytes(b",")?;
                        e.string(snake)?;
                        e.bytes(b":")?;
                        doc.write(value, e)?;
                    }
                    e.bytes(b"}")?;
                }
            }
        }
    }
    Ok(())
}
