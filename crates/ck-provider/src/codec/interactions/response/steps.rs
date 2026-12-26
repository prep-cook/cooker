use super::super::tools::utf8;
use super::step_scope::{Call, emit_call_signature, emit_signature};
use super::{
    PROTOCOL, State, StepKind, argument_bytes, first_nonblank, first_nonempty, members, node_bytes, path, signature,
    step_kind, write_synthetic,
};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
    event::{Kind, Scope},
};
use crate::xlate::{apply_patch::InputDecoder, responses_tools::unwrap_custom_tool_input};
use ck_stream::Writer;

impl State {
    /// `step.start`: a call opens its tool with its name, id and signature; other steps open
    /// a text or reasoning block. A step index already open closes first.
    pub(super) fn step_start(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        index: u64,
        step: Option<usize>,
    ) -> Result<()> {
        // One step is open at a time, as Go's Claude pair kept one active block.
        self.close_all(owner)?;
        let kind = match step {
            Some(step) => step_kind(doc, step)?,
            None => StepKind::Text,
        };
        let slot = match (kind, step) {
            (StepKind::Function, Some(step)) => {
                let name = first_nonblank(doc, &[doc.member(step, "name")?])?;
                let id = first_nonblank(doc, &[doc.member(step, "call_id")?, doc.member(step, "id")?])?;
                if self.has_patch_bridge && name.is_none() {
                    let bytes = |node: Option<usize>| node.map_or(Ok(Vec::new()), |n| node_bytes(doc, n));
                    self.pending(owner, index, bytes(id)?, bytes(signature(doc, step)?)?)?;
                    return Ok(());
                }
                match self.resolve_pending(owner, doc, index, step)? {
                    Some(slot) => slot,
                    None => {
                        let signature = signature(doc, step)?;
                        let call = Call {
                            doc,
                            name,
                            id,
                            signature,
                        };
                        self.open(owner, index, kind, Some(call), None)?
                    }
                }
            }
            (StepKind::Function, None) => {
                let call = Call {
                    doc,
                    name: None,
                    id: None,
                    signature: None,
                };
                self.open(owner, index, kind, Some(call), None)?
            }
            _ => self.open(owner, index, kind, None, None)?,
        };
        if let Some(step) = step
            && let Some(custom) = &mut self.steps[slot].custom
            && let Some(args) = doc.member(step, "arguments")?
        {
            let bytes = argument_bytes(owner, doc, args)?;
            // Static starts from Devin use an empty placeholder before the first fragment.
            if crate::gostr::trim_space(&bytes) != b"{}" && !bytes.is_empty() {
                custom.charge(bytes.len(), self.limit)?;
                if custom.patch.is_some() {
                    InputDecoder::default().finish(&bytes).map_err(|_| Error::Schema)?;
                }
                custom.snapshot = Some(bytes);
            }
        }
        if let Some(step) = step.filter(|_| kind != StepKind::Function)
            && let Some(signature) = signature(doc, step)?
        {
            self.signature(owner, doc, slot, signature)?;
        }
        Ok(())
    }

    /// The open step for `index`, opening one of `kind` when there is none (Go's lazy block).
    /// A delta of another kind than the open step closes it and opens its own (Go's Claude
    /// pair switched blocks the same way); a delta for another index closes the open step.
    fn ensure_step(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        index: u64,
        kind: StepKind,
        root: usize,
    ) -> Result<usize> {
        if let Some(slot) = self.slot(index)
            && self.steps[slot].kind == kind
        {
            return Ok(slot);
        }
        self.close_all(owner)?;
        if kind == StepKind::Function {
            let name = match doc.member(root, "step")? {
                Some(step) => doc.member(step, "name")?,
                None => None,
            };
            let call = Call {
                doc,
                name,
                id: None,
                signature: None,
            };
            return self.open(owner, index, kind, Some(call), None);
        }
        self.open(owner, index, kind, None, None)
    }

    /// `step.delta`: text, a reasoning summary, call arguments or a thought signature.
    pub(super) fn step_delta(&mut self, owner: &mut Writer, doc: &Document, index: u64, root: usize) -> Result<()> {
        let Some(delta) = doc.member(root, "delta")? else {
            return Ok(());
        };
        if !matches!(doc.node(delta)?.value, Value::Object) {
            return Ok(());
        }
        let kind = doc.member(delta, "type")?;
        let is = |value: &str| kind.is_some_and(|n| doc.string_is(n, value).unwrap_or(false));
        match () {
            () if is("thought_summary") => {
                let Some(text) = first_nonblank(doc, &[path(doc, delta, "content.text")?, doc.member(delta, "text")?])?
                else {
                    return Ok(());
                };
                let slot = self.ensure_step(owner, doc, index, StepKind::Thinking, root)?;
                self.text(owner, doc, slot, text, true)
            }
            () if is("arguments_delta") => self.arguments_delta(owner, doc, index, root, delta),
            () if is("thought_signature") => {
                let found = first_nonblank(
                    doc,
                    &[
                        doc.member(delta, "signature")?,
                        doc.member(delta, "thought_signature")?,
                        doc.member(delta, "thoughtSignature")?,
                    ],
                )?;
                match (found, self.slot(index)) {
                    (Some(signature), Some(slot)) => self.signature(owner, doc, slot, signature),
                    _ => Ok(()),
                }
            }
            _ => {
                // Text is kept even when it is only white space, as Go's Chat and Claude pairs
                // kept it; `content.text` is read too, as Go's Gemini pair did.
                let Some(text) = first_nonempty(doc, &[doc.member(delta, "text")?, path(doc, delta, "content.text")?])?
                else {
                    return Ok(());
                };
                let slot = self.ensure_step(owner, doc, index, StepKind::Text, root)?;
                self.text(owner, doc, slot, text, false)
            }
        }
    }

    fn arguments_delta(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        index: u64,
        root: usize,
        delta: usize,
    ) -> Result<()> {
        let arguments = doc.member(delta, "arguments")?;
        if (0..self.closed_patches.len()).any(|s| self.closed_patches[s] == index) {
            return match arguments {
                Some(n) if !doc.string_is(n, "").unwrap_or(false) => Err(Error::Schema),
                _ => Ok(()),
            };
        }
        let step = doc.member(root, "step")?;
        let resolved = if let Some(step) = step {
            self.resolve_pending(owner, doc, index, step)?
        } else {
            None
        };
        if self.has_patch_bridge && self.slot(index).is_none() && resolved.is_none() {
            let name = step.map(|n| doc.member(n, "name")).transpose()?.flatten();
            if first_nonblank(doc, &[name])?.is_none() {
                let at = self.pending(owner, index, Vec::new(), Vec::new())?;
                let pending = &mut self.pending_calls[at];
                if let Some(args) = arguments {
                    let bytes = argument_bytes(owner, doc, args)?;
                    let len = pending.raw.len().checked_add(bytes.len()).ok_or(Error::Limit)?;
                    if len > self.limit {
                        return Err(Error::EventTooLarge);
                    }
                    let held = pending.id.capacity().checked_add(pending.signature.capacity());
                    pending.permit.resize(
                        held.and_then(|n| n.checked_add(len.saturating_mul(2)))
                            .ok_or(Error::Limit)?,
                    )?;
                    pending.raw.extend_from_slice(&bytes);
                }
                pending.invalid |= doc.member(delta, "invalid_json_str")?.is_some();
                return Ok(());
            }
        }
        let slot = match resolved {
            Some(slot) => slot,
            None => self.ensure_step(owner, doc, index, StepKind::Function, root)?,
        };
        if let Some(step) = step {
            self.check_patch_identity(slot, doc, step)?;
        }
        if self.steps[slot].custom.as_ref().is_some_and(|c| c.patch.is_some())
            && doc.member(delta, "invalid_json_str")?.is_some()
        {
            return Err(Error::Schema);
        }
        self.arguments(owner, doc, slot, arguments, false)
    }

    /// One whole step of a body: a text block per content element, one reasoning block for a
    /// signed thought, whose signature signs all of it, or a signed call with its arguments.
    pub(super) fn whole_step(&mut self, owner: &mut Writer, doc: &Document, ordinal: u64, step: usize) -> Result<()> {
        let kind = step_kind(doc, step)?;
        let signature = signature(doc, step)?;
        if kind == StepKind::Function {
            let name = doc.member(step, "name")?;
            let id = first_nonblank(
                doc,
                &[
                    doc.member(step, "call_id")?,
                    doc.member(step, "id")?,
                    doc.member(step, "tool_use_id")?,
                ],
            )?;
            let call = Call {
                doc,
                name,
                id,
                signature,
            };
            let slot = self.open(owner, ordinal, kind, Some(call), None)?;
            if self.steps[slot].custom.as_ref().is_some_and(|c| c.patch.is_some())
                && doc.member(step, "invalid_json_str")?.is_some()
            {
                return Err(Error::Schema);
            }
            let arguments = match doc.member(step, "arguments")? {
                Some(n) => Some(n),
                None => doc.member(step, "args")?,
            };
            self.arguments(owner, doc, slot, arguments, true)?;
            return self.close(owner, slot);
        }
        if doc
            .member(step, "type")?
            .is_some_and(|n| doc.string_is(n, "function_result").unwrap_or(false))
        {
            return Ok(());
        }
        let mut texts = step_texts(doc, step, "content")?;
        if let Some(signature) = signature.filter(|_| kind == StepKind::Thinking) {
            // The signature signs the text wherever it stands; an unsigned summary is left out.
            if texts.is_empty() {
                texts = step_texts(doc, step, "summary")?;
            }
            let slot = self.open(owner, ordinal, kind, None, None)?;
            for text in texts {
                self.text(owner, doc, slot, text, true)?;
            }
            self.signature(owner, doc, slot, signature)?;
            return self.close(owner, slot);
        }
        for text in texts {
            let slot = self.open(owner, ordinal, kind, None, None)?;
            self.text(owner, doc, slot, text, kind == StepKind::Thinking)?;
            self.close(owner, slot)?;
        }
        Ok(())
    }

    fn text(&mut self, owner: &mut Writer, doc: &Document, slot: usize, text: usize, reasoning: bool) -> Result<()> {
        let scope = self.scope(slot)?;
        let key: &[u8] = if reasoning {
            b"{\"reasoning_content\":"
        } else {
            b"{\"content\":"
        };
        self.chunk(owner, scope, |e| {
            e.bytes(key)?;
            doc.write(text, e)?;
            e.bytes(b"}")
        })
    }

    pub(super) fn check_patch_identity(&self, slot: usize, doc: &Document, step: usize) -> Result<()> {
        let Some(custom) = self.steps[slot].custom.as_ref().filter(|c| c.patch.is_some()) else {
            return Ok(());
        };
        if let Some(name) = first_nonblank(doc, &[doc.member(step, "name")?])?
            && node_bytes(doc, name)? != custom.wire_name
        {
            return Err(Error::Schema);
        }
        if !custom.id.is_empty()
            && let Some(id) = first_nonblank(doc, &[doc.member(step, "call_id")?, doc.member(step, "id")?])?
            && node_bytes(doc, id)? != custom.id
        {
            return Err(Error::Schema);
        }
        Ok(())
    }

    pub(super) fn finish_custom(&mut self, owner: &mut Writer, slot: usize, final_args: Option<Vec<u8>>) -> Result<()> {
        let Some(mut custom) = self.steps[slot].custom.take() else {
            return Ok(());
        };
        if let Some(args) = &final_args {
            custom.charge(custom.retained(args.len())?, self.limit)?;
        }
        let args = final_args
            .as_deref()
            .or(custom.snapshot.as_deref())
            .unwrap_or(&custom.raw);
        let suffix = match &mut custom.patch {
            Some(patch) => {
                let suffix = patch.finish(args).map_err(|_| Error::Schema)?;
                if let Some(snapshot) = custom.snapshot.as_deref() {
                    // A final snapshot may re-escape the same input, but may not change it.
                    let mut initial = InputDecoder::default();
                    initial.finish(snapshot).map_err(|_| Error::Schema)?;
                    if initial.input() != patch.input() {
                        return Err(Error::Schema);
                    }
                }
                self.closed_patches.push(self.steps[slot].index)?;
                suffix
            }
            None => String::from_utf8(unwrap_custom_tool_input(args)).map_err(|_| Error::Utf8)?,
        };
        self.custom_chunk(owner, slot, &suffix)
    }

    fn custom_chunk(&mut self, owner: &mut Writer, slot: usize, fragment: &str) -> Result<()> {
        if fragment.is_empty() {
            return Ok(());
        }
        let scope = self.scope(slot)?;
        let tool = scope.tool_index.ok_or(Error::Schema)?;
        self.chunk(owner, scope, |e| {
            e.bytes(b"{\"tool_calls\":[{\"index\":")?;
            e.unsigned(tool)?;
            e.bytes(b",\"function\":{\"arguments\":")?;
            e.string(fragment)?;
            e.bytes(b"}}]}")
        })
    }

    pub(super) fn argument_fragment(&mut self, owner: &mut Writer, slot: usize, bytes: Vec<u8>) -> Result<()> {
        if let Some(custom) = &mut self.steps[slot].custom {
            custom.charge(custom.retained(bytes.len())?, self.limit)?;
            custom.raw.extend_from_slice(&bytes);
            let delta = match &mut custom.patch {
                Some(patch) => patch.push(&bytes).map_err(|_| Error::Schema)?,
                None => String::new(),
            };
            self.custom_chunk(owner, slot, &delta)
        } else {
            self.custom_chunk(owner, slot, utf8(&bytes)?)
        }
    }

    /// Call arguments: a string as it is, other JSON as its text. A whole call without
    /// arguments has `{}`, as Go's Chat pair wrote.
    fn arguments(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        slot: usize,
        arguments: Option<usize>,
        whole: bool,
    ) -> Result<()> {
        if self.steps[slot].custom.is_some() {
            let Some(args) = arguments else {
                return Ok(());
            };
            let bytes = argument_bytes(owner, doc, args)?;
            return if whole {
                self.finish_custom(owner, slot, Some(bytes))
            } else {
                self.argument_fragment(owner, slot, bytes)
            };
        }
        let scope = self.scope(slot)?;
        let tool = scope.tool_index.ok_or(Error::Schema)?;
        if arguments.is_none() && !whole {
            return Ok(());
        }
        self.chunk(owner, scope, |e| {
            e.bytes(b"{\"tool_calls\":[{\"index\":")?;
            e.unsigned(tool)?;
            e.bytes(b",\"function\":{\"arguments\":")?;
            match arguments {
                Some(n) if matches!(doc.node(n)?.value, Value::String(_)) => doc.write(n, e)?,
                Some(n) if !matches!(doc.node(n)?.value, Value::Null) => e.quoted_json(|e| doc.write(n, e))?,
                _ => e.string(if whole { "{}" } else { "" })?,
            }
            e.bytes(b"}}]}")
        })
    }

    fn signature(&mut self, owner: &mut Writer, doc: &Document, slot: usize, signature: usize) -> Result<()> {
        let scope = self.scope(slot)?;
        if self.steps[slot].kind == StepKind::Function {
            let held = &mut self.steps[slot].signature;
            return emit_call_signature(&mut self.emitter, owner, scope, held, &node_bytes(doc, signature)?);
        }
        emit_signature(&mut self.emitter, owner, scope, |e| doc.write(signature, e))
    }

    fn chunk(
        &mut self,
        owner: &mut Writer,
        scope: Scope,
        delta: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        self.finish_chunk(owner, scope, delta, None, None)
    }

    pub(super) fn finish_chunk(
        &mut self,
        owner: &mut Writer,
        scope: Scope,
        delta: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        finish: Option<&str>,
        native: Option<(&Document, usize)>,
    ) -> Result<()> {
        let base = self.base.as_ref().ok_or(Error::Schema)?;
        let synthetic = self.synthetic;
        self.emitter.emit(
            owner,
            Kind::Chunk,
            scope,
            |e| {
                members(base, e)?;
                e.bytes(b",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":")?;
                delta(e)?;
                e.bytes(b",\"finish_reason\":")?;
                match finish {
                    Some(reason) => e.string(reason)?,
                    None => e.bytes(b"null")?,
                }
                e.bytes(b"}]")
            },
            |e| {
                e.bytes(PROTOCOL)?;
                write_synthetic(synthetic, false, e)?;
                if let Some((doc, n)) = native {
                    e.bytes(b",\"native_finish_reason\":")?;
                    doc.write(n, e)?;
                }
                Ok(())
            },
        )?;
        Ok(())
    }
}

/// The texts of a whole step's `key`: a string, or the text of each element.
fn step_texts(doc: &Document, step: usize, key: &str) -> Result<Vec<usize>> {
    let mut texts = Vec::new();
    let Some(content) = doc.member(step, key)? else {
        return Ok(texts);
    };
    match doc.node(content)?.value {
        Value::String(_) => texts.push(content),
        Value::Array => {
            for part in doc.children(content)? {
                if matches!(doc.node(part)?.value, Value::Object)
                    && let Some(text) =
                        first_nonblank(doc, &[doc.member(part, "text")?, path(doc, part, "content.text")?])?
                {
                    texts.push(text);
                }
            }
        }
        _ => {}
    }
    Ok(texts)
}
