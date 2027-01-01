//! Messages thinking blocks replay as standalone items in the original block order.
use super::*;
use crate::signature::{self, Provider};

pub(super) fn family(doc: &Document, destination: &str, model: Option<&str>) -> Result<Provider> {
    if destination == ANTIGRAVITY || !is(doc, doc.required(doc.root(), "x_ck")?, "original_protocol", "anthropic")? {
        return Ok(Provider::Unknown);
    }
    let requested;
    let model = if let Some(model) = model {
        model
    } else if destination == "responses" && doc.member(doc.root(), "model")?.is_some() {
        requested = crate::exec::requested_model(doc)?;
        &requested
    } else {
        return Ok(Provider::Unknown);
    };
    let family = signature::provider_from_model_name(&crate::thinking::parse_suffix(model).model_name);
    Ok(match (destination, family) {
        ("codex", Provider::Gpt | Provider::Unknown) => Provider::Gpt,
        ("xai", Provider::Grok | Provider::Unknown) => Provider::Grok,
        ("codex" | "xai", _) => Provider::Unknown,
        (_, _) if family.supports_responses_replay() => family,
        _ => Provider::Unknown,
    })
}

pub(super) fn write(
    view: RequestView<'_>,
    content: usize,
    calls: Option<usize>,
    family: Provider,
    first: &mut bool,
    e: &mut Encoder<'_, '_>,
) -> Result<bool> {
    let doc = view.document;
    if family == Provider::Unknown || !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(false);
    }
    let x = doc.required(doc.root(), "x_ck")?;
    let Some(replay) = doc.member(x, "replay")? else {
        return Ok(false);
    };
    let mut signatures = doc
        .children(content)?
        .filter_map(|part| match signature(doc, replay, part, family) {
            Ok(Some(value)) => Some(Ok((part, value))),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        });
    let mut next = signatures.next().transpose()?;
    if next.is_none() {
        return Ok(false);
    }
    let order = doc.member(x, "anthropic_order")?;
    let mut calls = calls.map(|call| doc.children(call)).transpose()?.into_iter().flatten();
    let mut call = calls.next();
    let mut position = call_position(doc, order, call)?;
    let mut text_open = false;
    let mut block = 0;
    for part in doc.children(content)? {
        while let Some(current) = call.filter(|_| position == block) {
            end_text(&mut text_open, e)?;
            separate(first, e)?;
            write_call(doc, current, e)?;
            call = calls.next();
            position = call_position(doc, order, call)?;
            block += 1;
        }
        let kind = doc.required(part, "type")?;
        if next.as_ref().is_some_and(|(id, _)| *id == part) {
            let (_, value) = next.take().ok_or(Error::Schema)?;
            end_text(&mut text_open, e)?;
            separate(first, e)?;
            e.bytes(br#"{"type":"reasoning","summary":[],"encrypted_content":"#)?;
            e.string(&value)?;
            e.bytes(b"}")?;
            next = signatures.next().transpose()?;
        } else if !thought(doc, kind)? && !doc.string_is(kind, "tool_result")? {
            if text_open {
                e.bytes(b",")?;
            } else {
                separate(first, e)?;
                e.bytes(br#"{"type":"message","role":"assistant","content":["#)?;
                text_open = true;
            }
            write_part(view, part, true, e)?;
        }
        block += 1;
    }
    end_text(&mut text_open, e)?;
    for call in call.into_iter().chain(calls) {
        separate(first, e)?;
        write_call(doc, call, e)?;
    }
    write_results(view, content, first, e)?;
    Ok(true)
}

fn end_text(open: &mut bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if std::mem::take(open) { e.bytes(b"]}") } else { Ok(()) }
}

/// Calls are kept separately from content, but the binding preserves their original positions.
fn call_position(doc: &Document, order: Option<usize>, call: Option<usize>) -> Result<u64> {
    if let (Some(order), Some(call)) = (order, call) {
        for entry in doc.origins(call)? {
            if doc.node(entry)?.parent == Some(order) {
                return doc.unsigned(doc.required(entry, "block_index")?);
            }
        }
    }
    Ok(u64::MAX)
}

fn signature(doc: &Document, replay: usize, part: usize, family: Provider) -> Result<Option<String>> {
    if !is(doc, part, "type", "reasoning")? {
        return Ok(None);
    }
    for entry in doc.origins(part)? {
        if doc.node(entry)?.parent == Some(replay)
            && is(doc, entry, "kind", "anthropic")?
            && let Some(value) = doc.member(entry, "signature")?
        {
            let mut chars = doc.chars(value)?;
            let mut raw = String::new();
            while let Some(c) = chars.next_scalar()? {
                if !c.is_ascii() || raw.len() == signature::MAX_GPT_REASONING_SIGNATURE_LEN {
                    return Ok(None);
                }
                raw.push(c);
            }
            return Ok(signature::responses_replay_signature(family, &raw));
        }
    }
    Ok(None)
}
