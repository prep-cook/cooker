use super::*;
use crate::{boundary::is, codec::summary::Summary};

impl State {
    pub(super) fn summarize(&mut self, owner: &mut Writer, doc: &Document, summary: Summary) -> Result<()> {
        let root = doc.root();
        let mut usage = Accounting::default();
        if let Some(reported) = doc.member(root, "usage")?
            && !matches!(doc.node(reported)?.value, Value::Null)
        {
            usage.update(owner, doc, reported)?;
        }
        let mut publish =
            move |emitter: &mut Emitter, owner: &mut Writer| usage.emit(owner, emitter, Scope::default(), true);
        let Some(text) = summary_text(doc)? else {
            publish(&mut self.emitter, owner)?;
            return Err(Error::Truncated);
        };
        summary.publish(owner, self.identity, &mut self.terminal, &text, publish)
    }
}

fn summary_text(doc: &Document) -> Result<Option<String>> {
    let root = doc.root();
    if non_null(doc, root, "error")? {
        return Ok(None);
    }
    let choices = doc.required(root, "choices")?;
    if !matches!(doc.node(choices)?.value, Value::Array) {
        return Ok(None);
    }
    let mut out = None;
    for (index, choice) in doc.children(choices)?.enumerate() {
        if !is(doc, choice, "finish_reason", "stop")? {
            return Ok(None);
        }
        let message = doc.required(choice, "message")?;
        if non_null(doc, message, "function_call")? || non_null(doc, message, "refusal")? {
            return Ok(None);
        }
        if let Some(calls) = doc.member(message, "tool_calls")?
            && !matches!(doc.node(calls)?.value, Value::Null)
            && (!matches!(doc.node(calls)?.value, Value::Array) || doc.node(calls)?.first.is_some())
        {
            return Ok(None);
        }
        if index == 0
            && let Some(content) = doc.member(message, "content")?
            && !matches!(doc.node(content)?.value, Value::Null)
        {
            let value = text(doc, content)?;
            out = (!value.trim().is_empty()).then_some(value);
        }
    }
    Ok(out)
}

fn non_null(doc: &Document, parent: usize, key: &str) -> Result<bool> {
    doc.member(parent, key)?
        .map_or(Ok(false), |node| Ok(!matches!(doc.node(node)?.value, Value::Null)))
}
