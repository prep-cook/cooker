use super::*;
use crate::responses::{is, snapshot::equal};
use ck_provider::codec::json;

impl Reduction {
    pub(super) fn keep_answered_calls(&mut self, doc: &Document, input: &[usize]) -> Result<()> {
        let mut index = 0;
        while index < self.calls.len() {
            let call = &self.calls[index];
            if call.incomplete && !has_result(doc, input, &self.staging, call.id)? {
                let call = self.calls.remove(index);
                // An answer with a native search is rebuilt from its blocks.
                if let Some(at) = self
                    .blocks
                    .iter()
                    .position(|b| b.item == call.item && Some(b.block) == call.block)
                {
                    self.blocks.remove(at);
                }
            } else {
                index += 1;
            }
        }
        Ok(())
    }
}

pub(super) fn native(
    owner: &mut Writer,
    output: &mut Document,
    items: usize,
    doc: &Document,
    input: &[usize],
) -> Result<()> {
    output.retain_children(items, |output, item| {
        let function = is(output, item, "type", "function_call")?;
        if !(function || is(output, item, "type", "custom_tool_call")?) || !is(output, item, "status", "incomplete")? {
            return Ok(true);
        }
        if !has_result(doc, input, output, output.required(item, "call_id")?)? {
            return Ok(false);
        }
        output.remove(item, "status")?;
        if function {
            let args = output.required(item, "arguments")?;
            let bytes = crate::arguments::text(owner, output, args)?;
            let object = match output.import_json(owner, bytes) {
                Ok(value) => matches!(output.node(value)?.value, Value::Object),
                Err(error) if json::not_json(&error) => false,
                Err(error) => return Err(error),
            };
            if !object {
                output.replace(args, Value::Text("{}"))?;
            }
        }
        Ok(true)
    })
}

// An unanswered cut call need not be replayed. A supplied output still needs its call id.
fn has_result(doc: &Document, input: &[usize], calls: &Document, id: usize) -> Result<bool> {
    for &message in input {
        if is(doc, message, "role", "tool")?
            && let Some(result) = doc.member(message, "tool_call_id")?
            && equal(calls, id, doc, result)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
