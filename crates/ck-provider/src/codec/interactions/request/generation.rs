use super::{Ctx, Source, blank, calls::tool_name, is_lower, original, str_is, string_like};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};
use crate::gostr::GoStr;

/// Lazily opened `,"name":{...}` object.
struct Lazy {
    name: &'static [u8],
    open: bool,
}

impl Lazy {
    fn key(&mut self, key: &str, e: &mut Encoder<'_, '_>) -> Result<()> {
        if self.open {
            e.bytes(b",")?;
        } else {
            e.bytes(self.name)?;
            self.open = true;
        }
        e.string(key)?;
        e.bytes(b":")
    }

    fn close(self, e: &mut Encoder<'_, '_>) -> Result<()> {
        if self.open { e.bytes(b"}") } else { Ok(()) }
    }
}

pub(super) fn generation_config(ctx: &Ctx<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let root = doc.root();
    let x = doc.member(root, "x_ck")?;
    let mut g = Lazy {
        name: b",\"generation_config\":{",
        open: false,
    };
    let max = match doc.member(root, "max_completion_tokens")? {
        Some(n) => Some(n),
        None => doc.member(root, "max_tokens")?,
    };
    if let Some(max) = max {
        if ctx.antigravity && ctx.src == Source::Chat {
            // Written as `agent_config.max_total_tokens` below.
        } else {
            g.key("max_output_tokens", e)?;
            doc.write(max, e)?;
        }
    }
    let mut copied: &[(&str, &str)] = &[("temperature", "temperature"), ("top_p", "top_p")];
    if ctx.src == Source::Chat {
        copied = &[
            ("temperature", "temperature"),
            ("top_p", "top_p"),
            ("presence_penalty", "presence_penalty"),
            ("frequency_penalty", "frequency_penalty"),
            ("candidate_count", "n"),
        ];
    } else if ctx.src == Source::Gemini {
        copied = &[
            ("temperature", "temperature"),
            ("top_p", "top_p"),
            ("candidate_count", "n"),
            ("seed", "seed"),
            ("presence_penalty", "presence_penalty"),
            ("frequency_penalty", "frequency_penalty"),
        ];
    }
    if !(ctx.antigravity && ctx.src == Source::Chat) {
        for &(to, from) in copied {
            if let Some(value) = doc.member(root, from)? {
                g.key(to, e)?;
                doc.write(value, e)?;
            }
        }
        if let Some(stop) = doc.member(root, "stop")? {
            g.key("stop_sequences", e)?;
            doc.write(stop, e)?;
        }
    }
    if ctx.src == Source::Gemini {
        gemini_response_format(doc, root, &mut g, e)?;
    }
    tool_choice(ctx, &mut g, e)?;
    thinking(ctx, x, &mut g, e)?;
    if ctx.src == Source::Gemini {
        gemini_native(ctx, x, &mut g, e)?;
    }
    g.close(e)?;
    if ctx.antigravity
        && ctx.src == Source::Chat
        && let Some(max) = max
        && original(doc, "/agent_config")?.is_none()
    {
        e.bytes(b",\"agent_config\":{\"max_total_tokens\":")?;
        doc.write(max, e)?;
        e.bytes(b"}")?;
    }
    Ok(())
}

fn gemini_response_format(doc: &Document, root: usize, g: &mut Lazy, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(modalities) = doc.member(root, "modalities")? {
        g.key("response_modalities", e)?;
        doc.write(modalities, e)?;
    }
    // The Gemini response schema members the ingress kept beside the Chat `type`.
    if let Some(format) = doc.member(root, "response_format")?
        && matches!(doc.node(format)?.value, Value::Object)
    {
        for child in doc.children(format)? {
            let name = doc.node(child)?.name.ok_or(Error::Schema)?;
            if doc.name_is(name, "type")? {
                continue;
            }
            g.key(&snake(doc, name)?, e)?;
            doc.write(child, e)?;
        }
    }
    Ok(())
}

/// `generation_config.tool_choice`: a Chat client's choice as it is (with the Antigravity
/// rename); a Claude client's `auto`, `required` and named tool as its pair wrote them.
fn tool_choice(ctx: &Ctx<'_>, g: &mut Lazy, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let Some(choice) = doc.member(doc.root(), "tool_choice")? else {
        return Ok(());
    };
    match ctx.src {
        Source::Chat => {
            g.key("tool_choice", e)?;
            if matches!(doc.node(choice)?.value, Value::Object) {
                named_choice(ctx, choice, true, e)
            } else {
                doc.write(choice, e)
            }
        }
        Source::Anthropic => {
            if str_is(doc, choice, "auto")? {
                g.key("tool_choice", e)?;
                e.string("auto")
            } else if str_is(doc, choice, "required")? {
                g.key("tool_choice", e)?;
                e.string("required")
            } else if matches!(doc.node(choice)?.value, Value::Object) {
                let name = doc
                    .member(choice, "function")?
                    .map(|f| doc.member(f, "name"))
                    .transpose()?
                    .flatten();
                match name {
                    Some(name) if !blank(doc, name)? => {
                        g.key("tool_choice", e)?;
                        e.bytes(b"{\"type\":\"function\",\"name\":")?;
                        doc.write(name, e)?;
                        e.bytes(b"}")
                    }
                    _ => Ok(()),
                }
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// A Chat object choice, written member by member with the Antigravity rename of
/// `function.name` (or `name`).
fn named_choice(ctx: &Ctx<'_>, node: usize, top: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    e.bytes(b"{")?;
    let mut first = true;
    for child in doc.children(node)? {
        let name = doc.node(child)?.name.ok_or(Error::Schema)?;
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        if top && doc.name_is(name, "function")? && matches!(doc.node(child)?.value, Value::Object) {
            named_choice(ctx, child, false, e)?;
        } else if doc.name_is(name, "name")? && string_like(doc, child)? {
            tool_name(ctx, child, e)?;
        } else {
            doc.write(child, e)?;
        }
    }
    e.bytes(b"}")
}

/// The thinking controls each client's pair wrote: a Chat `reasoning_effort` as a lowercase
/// `thinking_level`; a Claude `thinking` as `none`, a budget, `high` or `auto`, then its effort;
/// a Gemini `thinkingConfig` as `thinking_config` plus the flattened level, budget and
/// summaries.
fn thinking(ctx: &Ctx<'_>, x: Option<usize>, g: &mut Lazy, e: &mut Encoder<'_, '_>) -> Result<()> {
    let doc = ctx.doc;
    let thinking = x.map(|x| doc.member(x, "thinking")).transpose()?.flatten();
    match ctx.src {
        Source::Chat => chat_thinking(doc, x, thinking, g, e),
        Source::Anthropic => anthropic_thinking(doc, thinking, g, e),
        Source::Gemini => gemini_thinking(ctx, x, thinking, g, e),
        Source::Other => Ok(()),
    }
}

fn chat_thinking(
    doc: &Document,
    x: Option<usize>,
    thinking: Option<usize>,
    g: &mut Lazy,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let effort = match doc.member(doc.root(), "reasoning_effort")? {
        Some(n) => Some(n),
        None => match (x, thinking) {
            (Some(x), Some(t)) => match doc.member(t, "effort")? {
                Some(n) => Some(n),
                None => crate::boundary::chat_effort(doc, x, t)?,
            },
            _ => None,
        },
    };
    if let Some(effort) = effort
        && string_like(doc, effort)?
    {
        g.key("thinking_level", e)?;
        lower_trimmed(doc, effort, e)?;
    }
    Ok(())
}

fn anthropic_thinking(doc: &Document, thinking: Option<usize>, g: &mut Lazy, e: &mut Encoder<'_, '_>) -> Result<()> {
    let Some(t) = thinking else {
        return Ok(());
    };
    let enabled = doc.member(t, "enabled")?;
    let adaptive = match doc.member(t, "native")? {
        Some(native) => is_lower(doc, native, "type", "adaptive")?,
        None => false,
    };
    let effort = doc
        .member(t, "effort")?
        .filter(|&n| string_like(doc, n).unwrap_or(false));
    if adaptive {
        if effort.is_none() {
            g.key("thinking_level", e)?;
            e.string("auto")?;
        }
    } else if let Some(enabled) = enabled {
        match doc.node(enabled)?.value {
            Value::Bool(false) if effort.is_none() => {
                g.key("thinking_level", e)?;
                e.string("none")?;
            }
            Value::Bool(true) => match doc.member(t, "budget_tokens")? {
                Some(budget) => {
                    g.key("thinking_config", e)?;
                    e.bytes(b"{\"thinking_budget\":")?;
                    doc.write(budget, e)?;
                    e.bytes(b"}")?;
                }
                None if effort.is_none() => {
                    g.key("thinking_level", e)?;
                    e.string("high")?;
                }
                None => {}
            },
            _ => {}
        }
    }
    if let Some(effort) = effort {
        g.key("thinking_level", e)?;
        lower_trimmed(doc, effort, e)?;
    }
    Ok(())
}

fn gemini_thinking(
    ctx: &Ctx<'_>,
    x: Option<usize>,
    thinking: Option<usize>,
    g: &mut Lazy,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let doc = ctx.doc;
    let Some(t) = thinking else {
        return Ok(());
    };
    let native = doc
        .member(t, "native")?
        .filter(|&n| doc.node(n).is_ok_and(|n| matches!(n.value, Value::Object)));
    let from_native = |camel: &str, snake: &str| -> Result<Option<usize>> {
        Ok(match native {
            Some(n) => match doc.member(n, camel)? {
                Some(v) => Some(v),
                None => doc.member(n, snake)?,
            },
            None => None,
        })
    };
    let budget = match gemini_budget(doc, t)? {
        Some(b) => Some(b),
        None => from_native("thinkingBudget", "thinking_budget")?.map(Budget::Node),
    };
    let level = match doc
        .member(t, "effort")?
        .filter(|&n| string_like(doc, n).unwrap_or(false))
    {
        Some(l) => Some(l),
        None => from_native("thinkingLevel", "thinking_level")?,
    };
    let include = match doc.member(t, "include")? {
        Some(i) => Some(i),
        None => from_native("includeThoughts", "include_thoughts")?,
    };
    gemini_thinking_config(doc, g, e, native, budget.as_ref(), level, include)?;
    if let Some(level) = level
        && string_like(doc, level)?
    {
        g.key("thinking_level", e)?;
        lower_trimmed(doc, level, e)?;
    }
    if let Some(budget) = &budget {
        g.key("thinking_budget", e)?;
        budget.write(doc, e)?;
    }
    if let Some(include) = include
        && !gemini_native_has(ctx, x, "thinkingSummaries")?
    {
        g.key("thinking_summaries", e)?;
        e.string(if matches!(doc.node(include)?.value, Value::Bool(true)) {
            "auto"
        } else {
            "none"
        })?;
    }
    Ok(())
}

fn gemini_thinking_config(
    doc: &Document,
    g: &mut Lazy,
    e: &mut Encoder<'_, '_>,
    native: Option<usize>,
    budget: Option<&Budget>,
    level: Option<usize>,
    include: Option<usize>,
) -> Result<()> {
    if budget.is_some() || level.is_some() || include.is_some() || native.is_some() {
        g.key("thinking_config", e)?;
        e.bytes(b"{")?;
        let mut first = true;
        let mut sep = |e: &mut Encoder<'_, '_>| -> Result<()> {
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            Ok(())
        };
        if let Some(budget) = budget {
            sep(e)?;
            e.bytes(b"\"thinking_budget\":")?;
            budget.write(doc, e)?;
        }
        if let Some(level) = level {
            sep(e)?;
            e.bytes(b"\"thinking_level\":")?;
            doc.write(level, e)?;
        }
        if let Some(include) = include {
            sep(e)?;
            e.bytes(b"\"include_thoughts\":")?;
            doc.write(include, e)?;
        }
        if let Some(native) = native {
            for child in doc.children(native)? {
                let name = doc.node(child)?.name.ok_or(Error::Schema)?;
                let key = snake(doc, name)?;
                if matches!(key.as_str(), "thinking_budget" | "thinking_level" | "include_thoughts") {
                    continue;
                }
                sep(e)?;
                e.string(&key)?;
                e.bytes(b":")?;
                doc.write(child, e)?;
            }
        }
        e.bytes(b"}")?;
    }
    Ok(())
}

/// A Gemini `thinkingBudget` as the ingress mapped it: the budget, 0 for thinking turned off,
/// -1 for dynamic thinking.
enum Budget {
    Node(usize),
    Off,
    Dynamic,
}

impl Budget {
    fn write(&self, doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
        match self {
            Self::Node(n) => doc.write(*n, e),
            Self::Off => e.bytes(b"0"),
            Self::Dynamic => e.bytes(b"-1"),
        }
    }
}

fn gemini_budget(doc: &Document, t: usize) -> Result<Option<Budget>> {
    if let Some(budget) = doc.member(t, "budget_tokens")? {
        return Ok(Some(Budget::Node(budget)));
    }
    Ok(match doc.member(t, "enabled")? {
        Some(n) => match doc.node(n)?.value {
            Value::Bool(false) => Some(Budget::Off),
            Value::Bool(true) => Some(Budget::Dynamic),
            _ => None,
        },
        None => None,
    })
}

/// The native Gemini `generationConfig` members the ingress kept as provider parameters,
/// snake-cased as the Gemini pair copied the whole config.
fn gemini_native(ctx: &Ctx<'_>, x: Option<usize>, g: &mut Lazy, e: &mut Encoder<'_, '_>) -> Result<()> {
    let Some(config) = gemini_config(ctx, x)? else {
        return Ok(());
    };
    let doc = ctx.doc;
    if !matches!(doc.node(config)?.value, Value::Object) {
        return Ok(());
    }
    for child in doc.children(config)? {
        let name = doc.node(child)?.name.ok_or(Error::Schema)?;
        g.key(&snake(doc, name)?, e)?;
        doc.write(child, e)?;
    }
    Ok(())
}

/// A member name snake-cased as the Gemini pair renamed config keys (`toSnakeCase` for ASCII
/// upper case).
fn snake(doc: &Document, name: crate::codec::document::Name) -> Result<String> {
    let mut key = String::new();
    let mut chars = doc.name_chars(name)?;
    while let Some(c) = chars.next_scalar()? {
        if c.is_uppercase() {
            if !key.is_empty() {
                key.push('_');
            }
            key.extend(c.to_lowercase());
        } else {
            key.push(c);
        }
    }
    Ok(key)
}

fn gemini_config(ctx: &Ctx<'_>, x: Option<usize>) -> Result<Option<usize>> {
    let doc = ctx.doc;
    let Some(x) = x else { return Ok(None) };
    let Some(params) = doc.member(x, "provider_parameters")? else {
        return Ok(None);
    };
    let Some(gemini) = doc.member(params, "gemini")? else {
        return Ok(None);
    };
    doc.member(gemini, "generationConfig")
}

fn gemini_native_has(ctx: &Ctx<'_>, x: Option<usize>, key: &str) -> Result<bool> {
    Ok(match gemini_config(ctx, x)? {
        Some(config) => ctx.doc.member(config, key)?.is_some(),
        None => false,
    })
}

/// Writes a string lowercased and trimmed of whitespace (Go `strings.ToLower(TrimSpace)`).
fn lower_trimmed(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut text = String::new();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    e.string(&text.trim().go_lower())
}
