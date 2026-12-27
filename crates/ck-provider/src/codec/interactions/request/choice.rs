//! Interactions names allowed tools by string, even when the client forces one function.

use super::{Ctx, Source, blank, calls, str_is};
use crate::boundary::is;
use crate::codec::{
    Error, Result,
    chat::request::gemini::unmapped_calling,
    document::{Document, Value},
    encode::Encoder,
};

pub(super) enum Choice {
    Mode(&'static str),
    Named(usize),
    Allowed { mode: &'static str, tools: usize },
}

pub(super) fn check(doc: &Document, src: Source) -> Result<()> {
    if src == Source::Gemini
        && let Some(x) = doc.member(doc.root(), "x_ck")?
        && let Some(parameters) = doc.member(x, "provider_parameters")?
        && let Some(native) = doc.member(parameters, "gemini")?
    {
        unmapped_calling(doc, native)?;
    }
    if let Some(choice) = read(doc, src)? {
        choice.names(doc, |_, _| Ok(()))?;
    }
    Ok(())
}

pub(super) fn read(doc: &Document, src: Source) -> Result<Option<Choice>> {
    let Some(choice) = doc.member(doc.root(), "tool_choice")? else {
        return Ok(None);
    };
    if src == Source::Other || matches!(doc.node(choice)?.value, Value::Null) {
        return Ok(None);
    }
    for (from, mode) in [("auto", "auto"), ("none", "none"), ("required", "any")] {
        if str_is(doc, choice, from)? {
            return Ok(Some(Choice::Mode(mode)));
        }
    }
    if src == Source::Anthropic {
        let Some(function) = doc.member(choice, "function")? else {
            return Ok(None);
        };
        if blank(doc, doc.required(function, "name")?)? {
            return Ok(None);
        }
    }
    if !is(doc, choice, "type", "allowed_tools")? {
        return Ok(Some(Choice::Named(choice)));
    }
    // Responses states the list flat; Chat and Gemini ingress nest it.
    let allowed = doc.member(choice, "allowed_tools")?.unwrap_or(choice);
    let tools = doc.required(allowed, "tools")?;
    let empty = doc.node(tools)?.first.is_none();
    let mode = if is(doc, allowed, "mode", "auto")? {
        if empty {
            return Ok(Some(Choice::Mode("none")));
        }
        "auto"
    } else if !empty && is(doc, allowed, "mode", "required")? {
        "any"
    } else {
        return Err(Error::Unsupported);
    };
    Ok(Some(Choice::Allowed { mode, tools }))
}

impl Choice {
    fn names(&self, doc: &Document, mut visit: impl FnMut(usize, Option<usize>) -> Result<()>) -> Result<()> {
        let mut function = |tool| {
            let key = if is(doc, tool, "type", "function")? {
                "function"
            } else if is(doc, tool, "type", "custom")? {
                "custom"
            } else {
                return Err(Error::Unsupported);
            };
            let name = doc.required(doc.member(tool, key)?.unwrap_or(tool), "name")?;
            crate::boundary::string(doc, name)?;
            visit(name, doc.member(tool, "namespace")?)
        };
        match *self {
            Self::Mode(_) => Ok(()),
            Self::Named(tool) => function(tool),
            Self::Allowed { tools, .. } => doc.children(tools)?.try_for_each(function),
        }
    }

    pub(super) fn write(self, ctx: &Ctx<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
        let mode = match self {
            Self::Mode(mode) => return e.string(mode),
            Self::Named(_) => "any",
            Self::Allowed { mode, .. } => mode,
        };
        e.bytes(b"{\"allowed_tools\":{\"mode\":")?;
        e.string(mode)?;
        e.bytes(b",\"tools\":[")?;
        let mut first = true;
        self.names(ctx.doc, |name, namespace| {
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            calls::qualified_name(ctx, name, namespace, e)
        })?;
        e.bytes(b"]}}")
    }
}
