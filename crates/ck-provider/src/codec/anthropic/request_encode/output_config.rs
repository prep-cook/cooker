use super::Thinking;
use crate::codec::chat::request::{gemini, json_schema};
use crate::codec::{Error, Result, document::Document, encode::Encoder};

pub(super) fn output_config(doc: &Document, x: usize, thinking: &Thinking, e: &mut Encoder<'_, '_>) -> Result<()> {
    let native = match doc.member(x, "provider_parameters")? {
        Some(provider) => match doc.member(provider, "anthropic")? {
            Some(native) => doc.member(native, "output_config")?,
            None => None,
        },
        None => None,
    };
    let format = match doc.member(doc.root(), "response_format")? {
        Some(format) if crate::boundary::is(doc, format, "type", "text")? || gemini::plain_text(doc, format)? => None,
        other => other,
    };
    let effort = matches!(
        thinking,
        Thinking::Native { effort: Some(_), .. } | Thinking::Adaptive(Some(_), _)
    );
    if native.is_none() && !effort && format.is_none() {
        return Ok(());
    }
    e.bytes(b",\"output_config\":{")?;
    let mut first = true;
    if let Some(native) = native {
        for field in doc.children(native)? {
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            doc.write_name(doc.node(field)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            doc.write(field, e)?;
        }
    }
    if effort {
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        e.bytes(b"\"effort\":")?;
        match thinking {
            Thinking::Native {
                effort: Some(value), ..
            } => doc.write(*value, e)?,
            Thinking::Adaptive(Some(level), _) => e.string(level)?,
            _ => unreachable!(),
        }
    }
    if let Some(format) = format {
        if !first {
            e.bytes(b",")?;
        }
        e.bytes(b"\"format\":{\"type\":")?;
        doc.write(doc.required(format, "type")?, e)?;
        // The fence admits Gemini JSON mode only with a schema.
        if json_schema::from_gemini(doc)? {
            let schema = gemini::json_mode(doc, format)?.ok_or(Error::Unsupported)?;
            e.bytes(b",\"schema\":")?;
            gemini::write_schema(doc, schema, e)?;
        } else if !crate::boundary::is(doc, x, "original_protocol", "anthropic")? {
            let schema = doc.required(format, "json_schema")?;
            crate::boundary::member(doc, schema, "schema", e)?;
        } else {
            let schema = doc.required(format, "json_schema")?;
            for field in doc.children(schema)? {
                e.bytes(b",")?;
                doc.write_name(doc.node(field)?.name.ok_or(Error::Schema)?, e)?;
                e.bytes(b":")?;
                doc.write(field, e)?;
            }
        }
        e.bytes(b"}")?;
    }
    e.bytes(b"}")
}
