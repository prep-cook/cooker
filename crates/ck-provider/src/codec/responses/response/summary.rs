use super::*;
use crate::codec::{client_tools, summary::Summary};

impl Ingress {
    /// The streamed generation is private; only its compaction item reaches the client.
    pub(crate) fn with_summary(&mut self, summary: Summary) {
        self.state.summary = Some(summary);
    }

    /// A synthesized response can report usage from the actual upstream's protocol.
    pub(in crate::codec) fn with_final_usage(mut self, publish: FinalUsage) -> Self {
        self.state.final_usage = Some(publish);
        self
    }
}

impl State {
    pub(super) fn summarize(&mut self, owner: &mut Writer, doc: &Document, root: usize, completed: bool) -> Result<()> {
        self.update_usage(owner, doc, root)?;
        if !completed
            || doc.member(root, "status")?.is_some() && !is(doc, root, "status", "completed")?
            || doc
                .member(root, "error")?
                .is_some_and(|n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null)))
        {
            return Err(Error::Truncated);
        }
        let text = summary_text(doc, root)?.ok_or(Error::Truncated)?;
        let summary = self.summary.take().ok_or(Error::Schema)?;
        let usage = std::mem::take(&mut self.usage);
        summary.publish(
            owner,
            self.identity,
            &mut self.terminal,
            &text,
            move |emitter, owner| usage.emit(owner, emitter, true),
        )
    }
}

fn summary_text(doc: &Document, root: usize) -> Result<Option<String>> {
    let output = doc.required(root, "output")?;
    if !matches!(doc.node(output)?.value, Value::Array) {
        return Err(Error::Schema);
    }
    let mut text = String::new();
    for item in doc.children(output)? {
        if is(doc, item, "type", "reasoning")? {
            continue;
        }
        if !is(doc, item, "type", "message")?
            || !is(doc, item, "role", "assistant")?
            || doc.member(item, "status")?.is_some() && !is(doc, item, "status", "completed")?
        {
            return Ok(None);
        }
        let content = doc.required(item, "content")?;
        if !matches!(doc.node(content)?.value, Value::Array) {
            return Err(Error::Schema);
        }
        for part in doc.children(content)? {
            if !is(doc, part, "type", "output_text")? {
                return Ok(None);
            }
            text.push_str(&client_tools::text(doc, doc.required(part, "text")?)?);
        }
    }
    Ok((!text.trim().is_empty()).then_some(text))
}
