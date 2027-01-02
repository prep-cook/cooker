use ck_stream::Writer;

use crate::codec::{
    BodyMode, Error, Operation, OwnedRequest, Result, client_tools,
    document::{Document, Value},
    encode, provenance,
    responses::request::native,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Native,
    Claude,
    Gemini,
    /// `native_items`: the destination accepts signed Claude blocks as well as local summaries.
    Summary {
        native_items: bool,
    },
}

/// Expands local summaries before provenance admission and rewrites only this attempt's history.
pub(crate) fn prepare(owner: &mut Writer, request: &mut OwnedRequest, route: Route) -> Result<bool> {
    let operation = request.operation;
    let doc = &mut request.document;
    let messages = doc.required(doc.root(), "messages")?;
    let compact = operation == Operation::Compact && matches!(route, Route::Summary { .. });
    let own_items = matches!(route, Route::Gemini | Route::Summary { native_items: false });
    let mut trigger = compact;
    let mut expanded = false;
    doc.retain_children(messages, |doc, message| {
        let Some(kind) = native(doc, message, "type")? else {
            return Ok(true);
        };
        if route != Route::Native
            && (operation == Operation::Generate || compact)
            && doc.string_is(kind, "compaction_trigger")?
        {
            trigger = true;
            return Ok(false);
        }
        if doc.string_is(kind, "compaction")? {
            expanded |= expand(owner, doc, message, own_items)?;
        }
        Ok(true)
    })?;
    if trigger {
        request.operation = prepare_trigger(doc, messages, route, compact)?;
    }
    if trigger || expanded {
        provenance::prune(owner, doc, |_| false)?;
    }
    Ok(trigger || expanded)
}

fn expand(owner: &mut Writer, doc: &mut Document, message: usize, required: bool) -> Result<bool> {
    let mut summary = None;
    for entry in doc.origins(message)? {
        if provenance::compaction(doc, entry)? {
            let signature = doc.required(entry, "signature")?;
            let signature = client_tools::text(doc, signature)?;
            if required || signature.starts_with(super::PREFIX) {
                summary = Some(super::unseal(&signature).map_err(|_| Error::Unsupported)?);
            }
            break;
        }
    }
    let Some(summary) = summary else {
        return if required { Err(Error::Unsupported) } else { Ok(false) };
    };
    let text = super::replay_text(&summary);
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
    doc.transplant(message, developer)?;
    Ok(true)
}

fn prepare_trigger(doc: &mut Document, messages: usize, route: Route, compact: bool) -> Result<Operation> {
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    for key in ["tool_choice", "parallel_tool_calls", "response_format"] {
        doc.remove(root, key)?;
    }
    if route == Route::Gemini {
        gemini_tools(doc, root, x, messages)?;
    } else {
        drop_tools(doc, root, x, messages)?;
    }
    if route == Route::Claude {
        // Only the upstream call is buffered. The client keeps its original stream mode.
        doc.remove(root, "stream")?;
        return Ok(Operation::Compact);
    }
    doc.remove(root, "metadata")?;
    doc.set(x, "compaction_summary", Value::Bool(compact))?;
    let prompt = doc.add(None, Value::Object)?;
    doc.append(messages, prompt)?;
    doc.set(prompt, "role", Value::Text("user"))?;
    doc.set(prompt, "content", Value::Text(super::SUMMARY_PROMPT))?;
    Ok(Operation::Generate)
}

fn gemini_tools(doc: &mut Document, root: usize, x: usize, messages: usize) -> Result<()> {
    let mut has_calls = false;
    for message in doc.children(messages)? {
        if let Some(calls) = doc.member(message, "tool_calls")? {
            has_calls |= doc.node(calls)?.first.is_some();
        }
    }
    if !has_calls {
        drop_tools(doc, root, x, messages)?;
    } else if let Some(tools) = doc.member(x, "tools")? {
        doc.retain_children(tools, |doc, entry| {
            let tool = doc.required(entry, "declaration")?;
            Ok(client_tools::kind_is(doc, tool, "custom")? || client_tools::kind_is(doc, tool, "namespace")?)
        })?;
    }
    Ok(())
}

fn drop_tools(doc: &mut Document, root: usize, x: usize, messages: usize) -> Result<()> {
    doc.remove(root, "tools")?;
    doc.remove(x, "tools")?;
    doc.retain_children(messages, |doc, message| {
        Ok(!native(doc, message, "type")?
            .map(|kind| doc.string_is(kind, "additional_tools"))
            .transpose()?
            .unwrap_or(false))
    })
}

pub(crate) fn summary_operation(doc: &Document) -> Result<Option<Operation>> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(None);
    };
    let Some(summary) = doc.member(x, "compaction_summary")? else {
        return Ok(None);
    };
    Ok(Some(if matches!(doc.node(summary)?.value, Value::Bool(true)) {
        Operation::Compact
    } else {
        Operation::Generate
    }))
}

pub(crate) fn check_summary_upload(body: &[u8], mode: BodyMode) -> std::result::Result<(), crate::exec::ExecError> {
    use crate::exec::{ExecError, FailureScope};
    use crate::json::{self, Kind};

    let streaming = mode == BodyMode::Streaming;
    let mut safe = true;
    json::parse(body).each(|key, value| {
        safe = match key.str().as_ref() {
            "tools" | "functions" => value.kind == Kind::Null || value.is_array() && value.array().is_empty(),
            "tool_choice" | "function_call" => value.kind == Kind::Null || value.str() == "none",
            "stream" if streaming => value.raw() == b"true",
            "stream" => value.raw() == b"false" || value.kind == Kind::Null,
            "compaction" => value.kind == Kind::Null,
            _ => true,
        };
        safe
    });
    if safe {
        Ok(())
    } else {
        Err(ExecError::local(
            400,
            FailureScope::Request,
            if streaming {
                "Compaction requires a streamed request without tools"
            } else {
                "Compaction requires a buffered request without tools"
            },
        ))
    }
}
