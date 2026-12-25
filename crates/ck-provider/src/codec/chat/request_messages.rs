// Validation; the client-side parsing is in ck-translate.
use super::*;

pub fn validate(doc: &Document) -> Result<()> {
    let root = doc.root();
    require_string(doc, doc.required(root, "model")?)?;
    let messages = doc.required(root, "messages")?;
    require_array(doc, messages)?;
    doc.with_table(|calls| validate_messages(doc, messages, calls))
}

/// Tool call IDs by hash, then message ordinal, then node: one sorted index replaces a history
/// rescan for every tool result.
type CallIndex = crate::codec::table::Table<(u64, u64, usize)>;
use std::collections::hash_map::RandomState;

fn index_calls(doc: &Document, messages: usize, calls: &mut CallIndex, hasher: &RandomState) -> Result<()> {
    for (ordinal, message) in doc.children(messages)?.enumerate() {
        if let Some(list) = doc.member(message, "tool_calls")?
            && matches!(doc.node(list)?.value, Value::Array)
        {
            for call in doc.children(list)? {
                if let Some(id) = doc.member(call, "id")? {
                    calls.push((string_hash(doc, id, hasher)?, ordinal as u64, id))?;
                }
            }
        }
    }
    calls.sort_unstable();
    Ok(())
}

/// Whether a tool call in a message before `ordinal` has the ID `result`.
fn prior_call(doc: &Document, calls: &CallIndex, hasher: &RandomState, result: usize, ordinal: u64) -> Result<bool> {
    let hash = string_hash(doc, result, hasher)?;
    let first = calls.partition_point(|&(h, _, _)| h < hash);
    for &(_, _, id) in calls[first..]
        .iter()
        .take_while(|&&(h, call_ordinal, _)| h == hash && call_ordinal < ordinal)
    {
        if doc.equal_strings(result, id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_messages(doc: &Document, messages: usize, calls: &mut CallIndex) -> Result<()> {
    let hasher = RandomState::new();
    index_calls(doc, messages, calls, &hasher)?;
    for (ordinal, message) in doc.children(messages)?.enumerate() {
        let role = doc.required(message, "role")?;
        let mut accepted = false;
        for value in ["system", "developer", "user", "assistant", "tool", "function"] {
            accepted |= doc.string_is(role, value)?;
        }
        if !accepted {
            return Err(Error::Unsupported);
        }
        if let Some(content) = doc.member(message, "content")? {
            match doc.node(content)?.value {
                Value::String(_) | Value::Text(_) | Value::Utf8Media | Value::Null => (),
                Value::Array => {
                    for part in doc.children(content)? {
                        let kind = doc.required(part, "type")?;
                        let mut supported = false;
                        for name in [
                            "text",
                            "reasoning",
                            "reasoning_summary",
                            "refusal",
                            "image",
                            "audio",
                            "video",
                            "document",
                            "tool_result",
                            "opaque",
                            "redacted",
                            "encrypted",
                        ] {
                            supported |= doc.string_is(kind, name)?;
                        }
                        if !supported {
                            return Err(Error::Unsupported);
                        }
                    }
                }
                _ if structured_output(doc, message)? => (),
                _ => return Err(Error::Schema),
            }
        }
        if let Some(calls) = doc.member(message, "tool_calls")? {
            require_array(doc, calls)?;
            for call in doc.children(calls)? {
                require_string(doc, doc.required(call, "id")?)?;
                let function = doc.required(call, "function")?;
                require_string(doc, doc.required(function, "name")?)?;
                let format = doc.required(call, "arguments_format")?;
                if !["json", "text", "invalid_json"]
                    .iter()
                    .try_fold(false, |known, value| {
                        Ok::<_, Error>(known || doc.string_is(format, value)?)
                    })?
                {
                    return Err(Error::Schema);
                }
            }
        }
        if doc.string_is(role, "tool")? {
            let result_id = doc.required(message, "tool_call_id")?;
            if !prior_call(doc, calls, &hasher, result_id, ordinal as u64)? {
                return Err(Error::Schema);
            }
        }
    }
    Ok(())
}

/// Whether `message` is a Responses call output, which may be any JSON value.
pub fn structured_output(doc: &Document, message: usize) -> Result<bool> {
    Ok(crate::codec::client_tools::from_responses(doc)? && doc.string_is(doc.required(message, "role")?, "tool")?)
}

fn string_hash(doc: &Document, node: usize, state: &impl std::hash::BuildHasher) -> Result<u64> {
    use std::hash::Hasher;
    let mut hasher = state.build_hasher();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        hasher.write_u32(c as u32);
    }
    Ok(hasher.finish())
}
