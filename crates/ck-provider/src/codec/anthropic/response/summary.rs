use super::*;
use crate::codec::summary::Summary;

impl State {
    pub(super) fn summarize(&mut self, owner: &mut Writer, doc: &Document, summary: Summary) -> Result<()> {
        let mut usage = Usage::default();
        let reported = doc.member(doc.root(), "usage")?;
        if let Some(reported) = reported {
            usage.update(owner, doc, reported)?;
        }
        let publish = move |emitter: &mut Emitter, owner: &mut Writer| {
            if reported.is_some() {
                emitter.emit(
                    owner,
                    Kind::Usage,
                    Scope::default(),
                    |e| {
                        e.bytes(b",\"usage\":")?;
                        usage.write(e, true)
                    },
                    |_| Ok(()),
                )?;
            }
            Ok(())
        };
        let Some(text) = summary_text(doc)? else {
            publish(&mut self.emitter, owner)?;
            return Err(Error::Truncated);
        };
        summary.publish(owner, self.identity, &mut self.terminal, &text, publish)?;
        self.completed = true;
        Ok(())
    }
}

fn summary_text(doc: &Document) -> Result<Option<String>> {
    let root = doc.root();
    if !is(doc, root, "stop_reason", "end_turn")? && !is(doc, root, "stop_reason", "stop_sequence")? {
        return Ok(None);
    }
    let content = doc.required(root, "content")?;
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(None);
    }
    let mut out = String::new();
    for block in doc.children(content)? {
        if is(doc, block, "type", "text")? {
            out.push_str(&text(doc, doc.required(block, "text")?)?);
        } else if !is(doc, block, "type", "thinking")? && !is(doc, block, "type", "redacted_thinking")? {
            return Ok(None);
        }
    }
    Ok((!out.trim().is_empty()).then_some(out))
}
