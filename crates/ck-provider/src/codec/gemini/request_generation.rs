//! `generationConfig`: the mapped sampling controls and limits, the response format and thinking.
use super::super::{request_foreign as foreign, request_schema};
use super::comma;
use crate::boundary::chat_effort;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};

/// Writes `,"generationConfig":{...}` when mapped controls or a native config exist.
pub(super) fn config(doc: &Document, x: Option<usize>, native: Option<usize>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut native_config = native.map(|n| doc.member(n, "generationConfig")).transpose()?.flatten();
    // A native null config returns as null unless mapped controls now fill the config.
    let null_config = match native_config {
        Some(n) => matches!(doc.node(n)?.value, Value::Null),
        None => false,
    };
    if null_config {
        native_config = None;
    }
    let thinking = x.map(|x| doc.member(x, "thinking")).transpose()?.flatten();
    let top_k = request_schema::top_k(doc, x)?;
    let config_present = native_config.is_some()
        || thinking.is_some()
        || top_k.is_some()
        || foreign::control(doc, "response_format")?.is_some()
        || foreign::control(doc, "max_completion_tokens")?.is_some()
        || !foreign::penalties(doc)?.is_empty()
        || super::super::request::config()
            .iter()
            .try_fold(false, |yes, (_, key)| {
                Ok::<_, Error>(yes || foreign::control(doc, key)?.is_some())
            })?;
    if config_present {
        e.bytes(b",\"generationConfig\":{")?;
        generation_config(doc, (thinking, top_k), native_config, e)?;
        e.bytes(b"}")?;
    } else if null_config {
        e.bytes(b",\"generationConfig\":null")?;
    } else if x
        .map(|x| doc.member(x, "gemini_empty_config"))
        .transpose()?
        .flatten()
        .is_some()
    {
        e.bytes(b",\"generationConfig\":{}")?;
    }
    Ok(())
}
/// Writes the members of `generationConfig`: mapped controls, Anthropic `top_k`, response schema,
/// thinking and the native config, comma-separated.
fn generation_config(
    doc: &Document,
    (thinking, top_k): (Option<usize>, Option<usize>),
    native_config: Option<usize>,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    let mut first = true;
    for &(wire, canonical) in super::super::request::config() {
        if let Some(n) = foreign::control(doc, canonical)? {
            comma(&mut first, e)?;
            e.string(wire)?;
            e.bytes(b":")?;
            if canonical == "modalities" {
                modalities(doc, n, e)?;
            } else if canonical == "stop" && super::super::string(doc, n).is_ok() {
                e.bytes(b"[")?;
                doc.write(n, e)?;
                e.bytes(b"]")?;
            } else {
                doc.write(n, e)?;
            }
        }
    }
    if foreign::control(doc, "max_tokens")?.is_none()
        && let Some(n) = foreign::control(doc, "max_completion_tokens")?
    {
        comma(&mut first, e)?;
        e.bytes(b"\"maxOutputTokens\":")?;
        doc.write(n, e)?;
    }
    for (wire, n) in foreign::penalties(doc)? {
        comma(&mut first, e)?;
        e.string(wire)?;
        e.bytes(b":")?;
        doc.write(n, e)?;
    }
    if let Some(n) = top_k {
        comma(&mut first, e)?;
        e.bytes(b"\"topK\":")?;
        doc.write(n, e)?;
    }
    if let Some(format) = foreign::control(doc, "response_format")? {
        if super::super::is(doc, format, "type", "json_object")? {
            comma(&mut first, e)?;
            e.bytes(b"\"responseMimeType\":\"application/json\"")?;
        }
        for key in ["responseMimeType", "responseSchema", "responseJsonSchema"] {
            if let Some(n) = doc.member(format, key)? {
                comma(&mut first, e)?;
                e.string(key)?;
                e.bytes(b":")?;
                doc.write(n, e)?;
            }
        }
        if let Some(schema) = doc.member(format, "json_schema")? {
            comma(&mut first, e)?;
            e.bytes(b"\"responseMimeType\":\"application/json\",\"responseJsonSchema\":")?;
            let schema = doc.member(schema, "schema")?.unwrap_or(schema);
            doc.write(schema, e)?;
        }
    }
    if let Some(thinking) = thinking {
        comma(&mut first, e)?;
        thinking_config(doc, thinking, e)?;
    }
    if let Some(config) = native_config {
        for n in doc.children(config)? {
            comma(&mut first, e)?;
            doc.write_name(doc.node(n)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            doc.write(n, e)?;
        }
    }
    Ok(())
}
/// Writes the modalities array in Gemini's upper-case spelling. Schema validation admits only
/// ASCII modality names.
pub(in crate::codec) fn modalities(doc: &Document, list: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"[")?;
    let mut first = true;
    for modality in doc.children(list)? {
        comma(&mut first, e)?;
        e.bytes(b"\"")?;
        let mut chars = doc.chars(modality)?;
        while let Some(c) = chars.next_scalar()? {
            e.escaped(c.to_ascii_uppercase().encode_utf8(&mut [0; 4]))?;
        }
        e.bytes(b"\"")?;
    }
    e.bytes(b"]")
}
/// Writes `"thinkingConfig":{...}` from the mapped controls and, for a Gemini source, the native
/// thinking config; another protocol's native members are not Gemini fields.
fn thinking_config(doc: &Document, thinking: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"\"thinkingConfig\":{")?;
    let mut first = true;
    for (canonical, wire) in [("budget_tokens", "thinkingBudget"), ("effort", "thinkingLevel")] {
        if let Some(n) = doc.member(thinking, canonical)? {
            comma(&mut first, e)?;
            e.string(wire)?;
            e.bytes(b":")?;
            doc.write(n, e)?;
        }
    }
    include_thoughts(doc, thinking, &mut first, e)?;
    let disabled = match doc.member(thinking, "enabled")? {
        Some(n) => matches!(doc.node(n)?.value, Value::Bool(false)),
        None => false,
    };
    let enabled = match doc.member(thinking, "enabled")? {
        Some(n) => matches!(doc.node(n)?.value, Value::Bool(true)),
        None => false,
    };
    if (disabled || enabled) && doc.member(thinking, "budget_tokens")?.is_none() {
        // Thinking on without a budget is the dynamic budget, -1; Gemini refuses a budget
        // beside `thinkingLevel`.
        if disabled || doc.member(thinking, "effort")?.is_none() {
            comma(&mut first, e)?;
            e.bytes(if disabled {
                b"\"thinkingBudget\":0"
            } else {
                b"\"thinkingBudget\":-1"
            })?;
        }
    }
    let x = doc.required(doc.root(), "x_ck")?;
    if let Some(effort) = chat_effort(doc, x, thinking)? {
        comma(&mut first, e)?;
        e.bytes(b"\"thinkingLevel\":")?;
        doc.write(effort, e)?;
    } else if let Some(budget) = chat_budget(doc, x, thinking)? {
        comma(&mut first, e)?;
        e.bytes(b"\"thinkingBudget\":")?;
        doc.write(budget, e)?;
    }
    if let Some(native) = doc.member(thinking, "native")?
        && super::super::is(doc, x, "original_protocol", "gemini")?
    {
        for n in doc.children(native)? {
            comma(&mut first, e)?;
            doc.write_name(doc.node(n)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            doc.write(n, e)?;
        }
    }
    e.bytes(b"}")
}
/// A Chat `reasoning` object's `max_tokens`, when no budget or effort says otherwise; Gemini
/// refuses a budget beside a level.
fn chat_budget(doc: &Document, x: usize, thinking: usize) -> Result<Option<usize>> {
    if !super::super::is(doc, x, "original_protocol", "chat")?
        || doc.member(thinking, "effort")?.is_some()
        || doc.member(thinking, "budget_tokens")?.is_some()
    {
        return Ok(None);
    }
    let Some(native) = doc.member(thinking, "native")? else {
        return Ok(None);
    };
    Ok(doc
        .member(native, "max_tokens")?
        .filter(|&n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))))
}
/// Writes `includeThoughts`: a Gemini client's boolean as sent, else whether a reasoning
/// summary, a Chat or Responses client's way to ask for thoughts, is wanted.
fn include_thoughts(doc: &Document, thinking: usize, first: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let gemini = foreign::gemini_source(doc)?;
    let mut include = doc.member(thinking, "include")?;
    if include.is_none()
        && !gemini
        && let Some(native) = doc.member(thinking, "native")?
    {
        include = doc.member(native, "summary")?;
    }
    let Some(n) = include else {
        return Ok(());
    };
    if !gemini && matches!(doc.node(n)?.value, Value::Null) {
        return Ok(());
    }
    comma(first, e)?;
    e.bytes(b"\"includeThoughts\":")?;
    if !gemini && super::super::string(doc, n).is_ok() {
        e.bytes(if doc.string_is(n, "none")? { b"false" } else { b"true" })
    } else {
        doc.write(n, e)
    }
}
