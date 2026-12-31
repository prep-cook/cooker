use ck_stream::Writer;

use crate::codec::{
    Error, Operation, Result, client_tools,
    document::{Document, Value},
    encode, provenance,
    responses::request::native,
};
use crate::{json as gj, responses_compaction as capsule};

/// Rewrites only this attempt's Responses history, keeping the bindings of surviving turns.
pub fn prepare_compaction(owner: &mut Writer, doc: &mut Document, operation: Operation) -> Result<bool> {
    if !matches!(operation, Operation::Generate | Operation::CountTokens) || !client_tools::from_responses(doc)? {
        return Ok(false);
    }
    let root = doc.root();
    let messages = doc.required(root, "messages")?;
    let mut trigger = false;
    let mut expanded = false;
    doc.retain_children(messages, |doc, message| {
        let Some(kind) = native(doc, message, "type")? else {
            return Ok(true);
        };
        if operation == Operation::Generate && doc.string_is(kind, "compaction_trigger")? {
            trigger = true;
            return Ok(false);
        }
        if doc.string_is(kind, "compaction")? {
            expand(owner, doc, message)?;
            expanded = true;
        }
        Ok(true)
    })?;
    if trigger {
        prepare_summary(doc, messages)?;
    }
    if trigger || expanded {
        provenance::prune(owner, doc, |_| false)?;
    }
    Ok(trigger || expanded)
}

fn expand(owner: &mut Writer, doc: &mut Document, message: usize) -> Result<()> {
    let mut summary = None;
    for entry in doc.origins(message)? {
        if provenance::compaction(doc, entry)? {
            let signature = doc.required(entry, "signature")?;
            let signature = client_tools::text(doc, signature)?;
            summary = Some(capsule::unseal(&signature).map_err(|_| Error::Unsupported)?);
            break;
        }
    }
    let text = capsule::replay_text(&summary.ok_or(Error::Unsupported)?);
    let message_json = encode::scratch(owner, |e| {
        e.bytes(b"{\"role\":\"developer\",\"content\":")?;
        e.string(&text)?;
        e.bytes(b"}")
    })?;
    let developer = doc.import_json(owner, message_json)?;
    // Prune the replaced item's provenance without disturbing a later signature's replay index.
    while let Some(entry) = doc.origins(message)?.next() {
        doc.bind_origin(entry, developer, None)?;
    }
    doc.transplant(message, developer)
}

fn prepare_summary(doc: &mut Document, messages: usize) -> Result<()> {
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    doc.set(x, "gemini_summary", Value::Bool(true))?;
    for key in ["tool_choice", "parallel_tool_calls", "response_format", "metadata"] {
        doc.remove(root, key)?;
    }
    let mut has_calls = false;
    for message in doc.children(messages)? {
        if let Some(calls) = doc.member(message, "tool_calls")? {
            has_calls |= doc.node(calls)?.first.is_some();
        }
    }
    if !has_calls {
        doc.remove(root, "tools")?;
        doc.remove(x, "tools")?;
        doc.retain_children(messages, |doc, message| {
            Ok(!native(doc, message, "type")?
                .map(|kind| doc.string_is(kind, "additional_tools"))
                .transpose()?
                .unwrap_or(false))
        })?;
    } else if let Some(tools) = doc.member(x, "tools")? {
        doc.retain_children(tools, |doc, entry| {
            let tool = doc.required(entry, "declaration")?;
            Ok(client_tools::kind_is(doc, tool, "custom")? || client_tools::kind_is(doc, tool, "namespace")?)
        })?;
    }
    let prompt = doc.add(None, Value::Object)?;
    doc.append(messages, prompt)?;
    doc.set(prompt, "role", Value::Text("user"))?;
    doc.set(prompt, "content", Value::Text(capsule::SUMMARY_PROMPT))?;
    Ok(())
}

pub(super) fn is_summary(doc: &Document) -> Result<bool> {
    doc.member(doc.root(), "x_ck")?
        .map_or(Ok(false), |x| Ok(doc.member(x, "gemini_summary")?.is_some()))
}

const DISABLED_TOOLS: &[u8] = br#"{"functionCallingConfig":{"mode":"NONE"}}"#;

/// Only function declarations needed to interpret history go to a summary.
pub(super) fn disable_tools(body: &mut Vec<u8>) -> Option<Vec<u8>> {
    let tools = gj::get(body, "tools");
    if tools
        .array()
        .iter()
        .any(|group| group.get("functionDeclarations").is_array())
    {
        let declarations = tools.raw().to_vec();
        gj::set_raw(body, "toolConfig", DISABLED_TOOLS);
        Some(declarations)
    } else {
        gj::delete(body, "tools");
        None
    }
}

/// Rules can drop the tool list but cannot add tools or enable calling them.
pub(super) fn tools_disabled(body: &[u8], declarations: Option<&[u8]>) -> bool {
    let mut tools = false;
    let mut disabled = false;
    let mut safe = true;
    gj::parse(body).each(|key, value| {
        safe = match key.str().as_ref() {
            "tools" if value.is_array() && value.array().is_empty() => !tools,
            "tools" if value.kind != gj::Kind::Null => {
                let unchanged = !tools && declarations == Some(value.raw());
                tools = true;
                unchanged
            }
            "toolConfig" if value.kind != gj::Kind::Null => {
                let unchanged = !disabled && value.raw() == DISABLED_TOOLS;
                disabled = true;
                unchanged
            }
            "tool_config" | "tool_choice" | "toolChoice" | "additional_tools" | "additionalTools" => {
                value.kind == gj::Kind::Null
            }
            _ => true,
        };
        safe
    });
    safe && (!tools || disabled)
}
