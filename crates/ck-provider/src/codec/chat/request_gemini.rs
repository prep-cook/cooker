//! Gemini function responses and JSON mode in the form the Chat, Anthropic and Responses
//! destinations write them.
use super::json_schema;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};

/// Ingress leaves a calling mode in a Gemini client's `toolConfig` when it cannot map it.
/// `VALIDATED` alone is Chat's default; any other one, or a list of names, limits what the model
/// may call, so a destination that does not take the member refuses it.
pub(crate) fn unmapped_calling(doc: &Document, native: usize) -> Result<()> {
    let Some(config) = doc.member(native, "toolConfig")? else {
        return Ok(());
    };
    if !matches!(doc.node(config)?.value, Value::Object) {
        return Ok(());
    }
    for key in ["functionCallingConfig", "function_calling_config"] {
        if let Some(calling) = doc.member(config, key)?
            && matches!(doc.node(calling)?.value, Value::Object)
        {
            super::super::request_schema::only(doc, calling, &["mode"])?;
            if let Some(mode) = doc.member(calling, "mode")?
                && !doc.string_is(mode, "VALIDATED")?
            {
                return Err(Error::Unsupported);
            }
        }
    }
    Ok(())
}

/// What a Gemini function response reports.
#[derive(Clone, Copy)]
pub enum Outcome {
    /// The `response.result` value, or the whole `response` when it has another shape.
    Result(usize),
    /// The `response.error` value.
    Error(usize),
}

/// The outcome of tool result `part` when it carries Gemini's native `result` (the
/// `functionResponse` less its id); `None` for any other tool result. A `response` holding
/// exactly one `result` or `error` member reports that value; any other object is the result
/// itself. Another `functionResponse` member such as `parts` or `willContinue` is refused.
pub fn outcome(doc: &Document, part: usize) -> Result<Option<Outcome>> {
    let Some(native) = doc.member(part, "result")? else {
        return Ok(None);
    };
    if !matches!(doc.node(native)?.value, Value::Object) {
        return Err(Error::Schema);
    }
    for member in doc.children(native)? {
        let name = doc.node(member)?.name.ok_or(Error::Schema)?;
        if !doc.name_is(name, "name")? && !doc.name_is(name, "response")? {
            return Err(Error::Unsupported);
        }
    }
    let response = doc.required(native, "response")?;
    if !matches!(doc.node(response)?.value, Value::Object) {
        return Err(Error::Schema);
    }
    let mut members = doc.children(response)?;
    let (Some(only), None) = (members.next(), members.next()) else {
        return Ok(Some(Outcome::Result(response)));
    };
    let name = doc.node(only)?.name.ok_or(Error::Schema)?;
    Ok(Some(if doc.name_is(name, "result")? {
        Outcome::Result(only)
    } else if doc.name_is(name, "error")? {
        Outcome::Error(only)
    } else {
        Outcome::Result(response)
    }))
}

/// Writes `,"<key>":` and a Gemini outcome as tool text: a string as it is, any other value as
/// its compact JSON serialization, then `,"is_error":true` for an error; returns false,
/// writing nothing, for any other tool result. Only the Anthropic fence admits an error.
pub(crate) fn write_outcome(doc: &Document, part: usize, key: &str, e: &mut Encoder<'_, '_>) -> Result<bool> {
    let Some(outcome) = outcome(doc, part)? else {
        return Ok(false);
    };
    let (Outcome::Result(value) | Outcome::Error(value)) = outcome;
    e.bytes(b",")?;
    e.string(key)?;
    e.bytes(b":")?;
    let text = matches!(
        doc.node(value)?.value,
        Value::String(_) | Value::Text(_) | Value::Fragments | Value::Utf8Media
    );
    if text {
        doc.write(value, e)?;
    } else {
        e.quoted_json(|e| doc.write(value, e))?;
    }
    if let Outcome::Error(_) = outcome {
        e.bytes(b",\"is_error\":true")?;
    }
    Ok(true)
}

/// Whether Gemini response format `format` asks for the default, plain text.
pub(crate) fn plain_text(doc: &Document, format: usize) -> Result<bool> {
    Ok(json_schema::from_gemini(doc)?
        && crate::boundary::is(doc, format, "responseMimeType", "text/plain")?
        && doc.member(format, "responseSchema")?.is_none()
        && doc.member(format, "responseJsonSchema")?.is_none())
}

/// The schema a Gemini `response_format` asks for, `None` for JSON mode without one. The
/// format must name `application/json` and at most one of `responseSchema` and
/// `responseJsonSchema`; another MIME type, such as `text/x.enum`, has no JSON Schema form. A
/// null member is unset, as in protobuf JSON.
pub fn json_mode(doc: &Document, format: usize) -> Result<Option<usize>> {
    let set = |key| -> Result<Option<usize>> {
        Ok(doc
            .member(format, key)?
            .filter(|&n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))))
    };
    match set("responseMimeType")? {
        Some(mime) if doc.string_is(mime, "application/json")? => (),
        _ => return Err(Error::Unsupported),
    }
    match (set("responseSchema")?, set("responseJsonSchema")?) {
        (Some(_), Some(_)) => Err(Error::Unsupported),
        (Some(schema), None) => {
            json_schema::check(doc, schema)?;
            Ok(Some(schema))
        }
        (None, Some(schema)) if matches!(doc.node(schema)?.value, Value::Object) => Ok(Some(schema)),
        (None, Some(_)) => Err(Error::Schema),
        (None, None) => Ok(None),
    }
}

/// Writes a schema [`json_mode`] returned as JSON Schema.
pub(crate) fn write_schema(doc: &Document, schema: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    if doc.name_is(doc.node(schema)?.name.ok_or(Error::Schema)?, "responseSchema")? {
        json_schema::write(doc, schema, e)
    } else {
        doc.write(schema, e)
    }
}

/// Writes the settings of a Gemini `generationConfig` that Chat has under another name.
pub(super) fn write_settings(doc: &Document, x: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut config = Some(x);
    for key in ["provider_parameters", "gemini", "generationConfig"] {
        config = match config {
            Some(node) => doc.member(node, key)?,
            None => None,
        };
    }
    let Some(config) = config else {
        return Ok(());
    };
    for (from, to) in [
        ("presencePenalty", "presence_penalty"),
        ("frequencyPenalty", "frequency_penalty"),
        ("seed", "seed"),
    ] {
        if let Some(value) = doc.member(config, from)? {
            e.bytes(b",")?;
            e.string(to)?;
            e.bytes(b":")?;
            doc.write(value, e)?;
        }
    }
    Ok(())
}
