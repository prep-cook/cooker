use super::request::Sampling;
use crate::codec::{
    Error, Result,
    document::{Document, Name, Value},
};

const HINTS: &[&str] = &[
    "seed",
    "frequency_penalty",
    "presence_penalty",
    "logit_bias",
    "top_logprobs",
];

pub(super) fn validate(doc: &Document, root: usize, enabled: bool) -> Result<()> {
    if !enabled {
        for &key in HINTS
            .iter()
            .chain(&["n", "logprobs", "modalities", "audio", "prediction"])
        {
            if doc.member(root, key)?.is_some() {
                return Err(Error::Unsupported);
            }
        }
        return Ok(());
    }
    let gemini = protocol(doc, "gemini")?;
    if let Some(n) = doc.member(root, "n")?
        && !matches!(doc.node(n)?.value, Value::Null)
        && doc.unsigned(n)? != 1
    {
        return Err(Error::UnsupportedParameter(if gemini { "candidateCount" } else { "n" }));
    }
    if let Some(n) = doc.member(root, "logprobs")?
        && matches!(doc.node(n)?.value, Value::Bool(true))
    {
        return Err(Error::UnsupportedParameter("logprobs"));
    }
    if let Some(n) = doc.member(root, "modalities")?
        && !matches!(doc.node(n)?.value, Value::Null)
    {
        for modality in doc.children(n)? {
            if !doc.string_is(modality, "text")? {
                return Err(Error::UnsupportedParameter(if gemini {
                    "responseModalities"
                } else {
                    "modalities"
                }));
            }
        }
    }
    for key in ["audio", "prediction"] {
        if let Some(n) = doc.member(root, key)?
            && !matches!(doc.node(n)?.value, Value::Null)
        {
            return Err(Error::UnsupportedParameter(key));
        }
    }
    Ok(())
}

pub(super) fn unsupported_format(doc: &Document, enabled: bool) -> Result<Error> {
    if !enabled {
        return Ok(if protocol(doc, "anthropic")? {
            Error::UnsupportedClientFormat
        } else {
            Error::Unsupported
        });
    }
    if protocol(doc, "anthropic")? {
        return Ok(Error::UnsupportedParameter("output_config.format"));
    }
    Ok(Error::UnsupportedParameter(if protocol(doc, "gemini")? {
        "responseMimeType"
    } else if protocol(doc, "responses")? {
        "text.format"
    } else {
        "response_format"
    }))
}

fn protocol(doc: &Document, name: &str) -> Result<bool> {
    super::is(doc, doc.required(doc.root(), "x_ck")?, "original_protocol", name)
}

/// Gemini keeps the controls without a shared field in its generation config.
pub(super) fn gemini(doc: &Document, config: usize) -> Result<()> {
    if matches!(doc.node(config)?.value, Value::Null) {
        return Ok(());
    }
    for field in doc.children(config)? {
        let key = doc.node(field)?.name.ok_or(Error::Schema)?;
        if doc.name_is(key, "topK")? || doc.name_is(key, "top_k")? {
            if !matches!(doc.node(field)?.value, Value::Null) {
                doc.unsigned(field)?;
            }
        } else if doc.name_is(key, "responseLogprobs")? || doc.name_is(key, "response_logprobs")? {
            match doc.node(field)?.value {
                Value::Bool(true) => {
                    let name = if doc.name_is(key, "responseLogprobs")? {
                        "responseLogprobs"
                    } else {
                        "response_logprobs"
                    };
                    return Err(Error::UnsupportedParameter(name));
                }
                Value::Bool(false) | Value::Null => (),
                _ => return Err(Error::Schema),
            }
        } else if doc.name_is(key, "speechConfig")? {
            return Err(Error::UnsupportedParameter("speechConfig"));
        } else if !["presencePenalty", "frequencyPenalty", "logprobs"]
            .iter()
            .try_fold(false, |found, key_name| {
                Ok::<_, Error>(found || doc.name_is(key, key_name)?)
            })?
        {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

pub(super) fn gemini_top_k(doc: &Document, provider: usize) -> Result<Option<usize>> {
    let Some(gemini) = doc.member(provider, "gemini")? else {
        return Ok(None);
    };
    let Some(config) = doc.member(gemini, "generationConfig")? else {
        return Ok(None);
    };
    if matches!(doc.node(config)?.value, Value::Null) {
        return Ok(None);
    }
    let value = doc.member(config, "topK")?.or(doc.member(config, "top_k")?);
    match value {
        Some(n) if !matches!(doc.node(n)?.value, Value::Null) => Ok(Some(n)),
        _ => Ok(None),
    }
}

pub(super) fn sampling_fields(doc: &Document, sampling: Option<Sampling>, thinking: bool) -> Result<(bool, bool)> {
    let chat = protocol(doc, "chat")?;
    let keep = |key, range, places| {
        if sampling == Some(Sampling::Unsupported) {
            return Ok(false);
        }
        let Some(n) = doc.member(doc.root(), key)? else {
            return Ok(false);
        };
        match doc.node(n)?.value {
            Value::Null if chat => Ok(false),
            Value::Unsigned(n) if thinking => Ok(n == 1),
            _ if thinking => crate::codec::chat::request_schema::number_in_range(doc, n, range, places),
            _ => Ok(true),
        }
    };
    let temperature = keep("temperature", (1, 1), 0)?;
    // On models that accept only one control, prefer a temperature we will actually send.
    let top_p = !(sampling == Some(Sampling::Exclusive) && temperature) && keep("top_p", (95, 100), 2)?;
    Ok((temperature, top_p))
}

pub(super) fn omit(doc: &Document, name: Name, enabled: bool, (temperature, top_p): (bool, bool)) -> Result<bool> {
    if enabled {
        for &key in HINTS
            .iter()
            .chain(&["n", "logprobs", "modalities", "audio", "prediction"])
        {
            if doc.name_is(name, key)? {
                return Ok(true);
            }
        }
    }
    Ok((!temperature && doc.name_is(name, "temperature")?) || (!top_p && doc.name_is(name, "top_p")?))
}
