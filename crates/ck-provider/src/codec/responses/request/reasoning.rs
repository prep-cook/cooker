use super::super::{chat_effort, is};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};

/// Writes `,"reasoning":{...}` from the thinking options. Another protocol's budget is the effort
/// it stands for ([`budget_effort`]) unless it gives one; its other settings are not Responses
/// members, except that its `include` is a summary setting as a string, and Gemini's
/// `includeThoughts: true` asks for `auto` summaries unless thinking is off. A Chat `reasoning`
/// object gives its `effort` and `summary`. Thinking switched off with no effort given is
/// `effort: "none"`, the Responses form of the disable.
pub(super) fn write_reasoning_options(
    doc: &Document,
    x: usize,
    thinking: usize,
    codex: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let native = is(doc, x, "original_protocol", "responses")?;
    let off = match doc.member(thinking, "enabled")? {
        Some(n) => matches!(doc.node(n)?.value, Value::Bool(false)),
        None => false,
    };
    let mut open = false;
    let mut effort = false;
    for f in doc.children(thinking)? {
        let name = doc.node(f)?.name.ok_or(Error::Schema)?;
        if !native
            && doc.name_is(name, "effort")?
            && let Some(level) = gemini_level(doc, f)?
        {
            if !level.is_empty() {
                effort = true;
                key(&mut open, e)?;
                e.bytes(b"\"effort\":")?;
                e.string(level)?;
            }
            continue;
        }
        let include = doc.name_is(name, "include")?;
        let summary = include && matches!(doc.node(f)?.value, Value::String(_) | Value::Text(_));
        let auto = include && !native && !off && matches!(doc.node(f)?.value, Value::Bool(true));
        if !native && !summary && !auto && !doc.name_is(name, "effort")? {
            continue;
        }
        effort |= !include && doc.name_is(name, "effort")?;
        key(&mut open, e)?;
        if include {
            e.string("summary")?;
        } else {
            doc.write_name(name, e)?;
        }
        e.bytes(b":")?;
        if auto {
            e.string("auto")?;
        } else {
            doc.write(f, e)?;
        }
    }
    if let Some(chat) = chat_effort(doc, x, thinking)? {
        key(&mut open, e)?;
        e.bytes(b"\"effort\":")?;
        doc.write(chat, e)?;
        effort = true;
    }
    if !native
        && !off
        && !effort
        && let Some(level) = budget_effort(doc, thinking, codex)?
    {
        key(&mut open, e)?;
        e.bytes(b"\"effort\":")?;
        e.string(level)?;
    }
    if off && !effort {
        key(&mut open, e)?;
        e.bytes(b"\"effort\":\"none\"")?;
    }
    if let Some(summary) = chat_summary(doc, x, thinking)? {
        key(&mut open, e)?;
        e.bytes(b"\"summary\":")?;
        doc.write(summary, e)?;
    }
    if native && !open {
        e.bytes(b",\"reasoning\":{}")
    } else if open {
        e.bytes(b"}")
    } else {
        Ok(())
    }
}
/// The `summary` of a Chat `reasoning` object.
fn chat_summary(doc: &Document, x: usize, thinking: usize) -> Result<Option<usize>> {
    if !is(doc, x, "original_protocol", "chat")? {
        return Ok(None);
    }
    match doc.member(thinking, "native")? {
        Some(object) => doc.member(object, "summary"),
        None => Ok(None),
    }
}
/// The effort of a Gemini `thinkingLevel` in its enum spelling, empty for the unset one; `None`
/// for any other value.
fn gemini_level(doc: &Document, value: usize) -> Result<Option<&'static str>> {
    if !matches!(doc.node(value)?.value, Value::String(_)) {
        return Ok(None);
    }
    for (name, level) in [
        ("THINKING_LEVEL_UNSPECIFIED", ""),
        ("MINIMAL", "minimal"),
        ("LOW", "low"),
        ("MEDIUM", "medium"),
        ("HIGH", "high"),
    ] {
        if doc.string_is(value, name)? {
            return Ok(Some(level));
        }
    }
    Ok(None)
}
/// The effort another protocol's thinking without one stands for: the level of its token budget
/// (`budget_tokens`, or `max_tokens` or `enabled: false` of a Chat `reasoning` object), and for
/// Anthropic adaptive thinking the `xhigh` Codex is asked for. `None` leaves the model's default.
pub(super) fn budget_effort(doc: &Document, thinking: usize, codex: bool) -> Result<Option<&'static str>> {
    let native = doc
        .member(thinking, "native")?
        .filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Object)));
    let budget = match (doc.member(thinking, "budget_tokens")?, native) {
        (Some(budget), _) => Some(budget),
        (None, Some(native)) => doc.member(native, "max_tokens")?,
        (None, None) => None,
    };
    if let Some(budget) = budget.filter(|&n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))) {
        let tokens = i64::try_from(doc.unsigned(budget)?).unwrap_or(i64::MAX);
        return Ok(crate::thinking::convert_budget_to_level(tokens));
    }
    let Some(native) = native else {
        return Ok(None);
    };
    if let Some(enabled) = doc.member(native, "enabled")?
        && matches!(doc.node(enabled)?.value, Value::Bool(false))
    {
        return Ok(Some(crate::thinking::LEVEL_NONE));
    }
    Ok((codex && is(doc, native, "type", "adaptive")?).then_some(crate::thinking::LEVEL_XHIGH))
}
/// Opens the `reasoning` object before its first member, else separates the next one.
fn key(open: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(if *open { b"," } else { b",\"reasoning\":{" })?;
    *open = true;
    Ok(())
}
