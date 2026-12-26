use super::super::tools::utf8;
use super::{
    CallSignature, CustomInput, PROTOCOL, PendingCall, State, Step, StepKind, first_nonblank, node_bytes, signature,
    tool_name,
};
use crate::codec::{
    Error, Result,
    document::Document,
    encode::Encoder,
    event::{Emitter, Kind, Scope},
    media,
};
use crate::xlate::{apply_patch::InputDecoder, responses_tools::Identity};
use ck_stream::Writer;

/// What a function step says of its call.
#[derive(Clone, Copy)]
pub(super) struct Call<'a> {
    pub(super) doc: &'a Document,
    pub(super) name: Option<usize>,
    pub(super) id: Option<usize>,
    pub(super) signature: Option<usize>,
}

impl State {
    pub(super) fn slot(&self, index: u64) -> Option<usize> {
        self.steps.iter().position(|s| s.index == index)
    }

    pub(super) fn scope(&self, slot: usize) -> Result<Scope> {
        let step = &self.steps[slot];
        Ok(Scope {
            choice_index: Some(0),
            item_id: Some(media::local_id(b'i', step.item)?),
            block_index: Some(step.item),
            tool_index: step.tool,
            tool_call_id: match step.tool {
                Some(_) => Some(media::local_id(b't', step.item)?),
                None => None,
            },
            ..Scope::default()
        })
    }

    /// Opens a step: its item, its block and, for a call, the tool with its name and native id.
    /// A call's signature goes ahead of the call: an egress that gives it an item of its own
    /// publishes that item first. `pending` holds the id and signature that came before its name.
    pub(super) fn open(
        &mut self,
        owner: &mut Writer,
        index: u64,
        kind: StepKind,
        call: Option<Call<'_>>,
        pending: Option<&PendingCall>,
    ) -> Result<usize> {
        let fallback_id: &[u8] = pending.map_or(&[], |p| p.id.as_slice());
        let item = self.next_item;
        self.next_item += 1;
        let tool = if kind == StepKind::Function {
            let tool = self.next_tool;
            self.next_tool += 1;
            self.saw_tool = true;
            Some(tool)
        } else {
            None
        };
        let wire_name = match call.and_then(|c| Some((c.doc, c.name?))) {
            Some((doc, name)) if !self.tools.is_empty() => node_bytes(doc, name)?,
            _ => Vec::new(),
        };
        let identity = self.tools.get(&wire_name);
        let custom = match identity {
            Some(identity) if identity.custom => {
                let id = match call.and_then(|c| Some((c.doc, c.id?))) {
                    Some((doc, id)) => node_bytes(doc, id)?,
                    _ => fallback_id.to_vec(),
                };
                let bytes = wire_name.capacity().checked_add(id.capacity()).ok_or(Error::Limit)?;
                Some(Box::new(CustomInput {
                    wire_name,
                    id,
                    raw: Vec::new(),
                    patch: identity.apply_patch.then(InputDecoder::default),
                    snapshot: None,
                    permit: owner.reserve_metadata(bytes)?,
                }))
            }
            _ => None,
        };
        let slot = self.steps.push(Step {
            index,
            kind,
            item,
            tool,
            custom,
            signature: CallSignature {
                bytes: Vec::new(),
                permit: owner.reserve_metadata(0)?,
            },
        })?;
        let scope = self.scope(slot)?;
        emit_step_start(&mut self.emitter, owner, scope, kind)?;
        if let Some(call) = call {
            let signature = match call.signature {
                Some(signature) => node_bytes(call.doc, signature)?,
                None => pending.map_or_else(Vec::new, |p| p.signature.clone()),
            };
            let held = &mut self.steps[slot].signature;
            emit_call_signature(&mut self.emitter, owner, scope, held, &signature)?;
            emit_tool_start(
                &mut self.emitter,
                owner,
                scope,
                call,
                identity,
                self.antigravity,
                fallback_id,
            )?;
        }
        Ok(slot)
    }

    /// Closes the step in `slot`: the tool, the block and the item.
    pub(super) fn close(&mut self, owner: &mut Writer, slot: usize) -> Result<()> {
        let scope = self.scope(slot)?;
        if self.steps[slot].kind == StepKind::Function {
            self.finish_custom(owner, slot, None)?;
            self.emitter.emit(
                owner,
                Kind::ToolEnd,
                scope,
                |e| e.bytes(b",\"status\":\"completed\""),
                |_| Ok(()),
            )?;
        }
        self.emitter
            .emit(owner, Kind::BlockEnd, scope, |_| Ok(()), |_| Ok(()))?;
        // The item is the message around the block, not the call or reasoning item split out of it.
        self.emitter.emit(
            owner,
            Kind::ItemEnd,
            Scope {
                block_index: None,
                tool_index: None,
                tool_call_id: None,
                ..scope
            },
            |e| e.bytes(b",\"status\":\"completed\""),
            |_| Ok(()),
        )?;
        self.steps.swap_remove(slot);
        Ok(())
    }

    pub(super) fn close_all(&mut self, owner: &mut Writer) -> Result<()> {
        while !self.steps.is_empty() {
            // Close in opening order.
            let first = (0..self.steps.len())
                .min_by_key(|&s| self.steps[s].item)
                .ok_or(Error::Schema)?;
            self.close(owner, first)?;
        }
        Ok(())
    }

    fn pending_slot(&self, index: u64) -> Option<usize> {
        (0..self.pending_calls.len()).find(|&slot| self.pending_calls[slot].index == index)
    }

    pub(super) fn pending(&mut self, owner: &mut Writer, index: u64, id: Vec<u8>, signature: Vec<u8>) -> Result<usize> {
        if let Some(slot) = self.pending_slot(index) {
            return Ok(slot);
        }
        let bytes = id.capacity().checked_add(signature.capacity()).ok_or(Error::Limit)?;
        self.pending_calls.push(PendingCall {
            index,
            permit: owner.reserve_metadata(bytes)?,
            id,
            signature,
            raw: Vec::new(),
            invalid: false,
        })
    }

    pub(super) fn resolve_pending(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        index: u64,
        step: usize,
    ) -> Result<Option<usize>> {
        let Some(pending) = self.pending_slot(index) else {
            return Ok(None);
        };
        let Some(name) = first_nonblank(doc, &[doc.member(step, "name")?])? else {
            return Ok(None);
        };
        let pending = self.pending_calls.swap_remove(pending);
        let id = first_nonblank(doc, &[doc.member(step, "call_id")?, doc.member(step, "id")?])?;
        let patch = self
            .tools
            .get(&node_bytes(doc, name)?)
            .is_some_and(|tool| tool.apply_patch);
        if patch
            && (pending.invalid
                || id.is_some_and(|id| !pending.id.is_empty() && node_bytes(doc, id).is_ok_and(|id| id != pending.id)))
        {
            return Err(Error::Schema);
        }
        self.close_all(owner)?;
        let slot = self.open(
            owner,
            index,
            StepKind::Function,
            Some(Call {
                doc,
                name: Some(name),
                id,
                signature: signature(doc, step)?,
            }),
            Some(&pending),
        )?;
        if !pending.raw.is_empty() {
            self.argument_fragment(owner, slot, pending.raw)?;
        }
        Ok(Some(slot))
    }
}

fn emit_step_start(emitter: &mut Emitter, owner: &mut Writer, scope: Scope, kind: StepKind) -> Result<()> {
    emitter.emit(
        owner,
        Kind::ItemStart,
        scope,
        |e| e.bytes(b",\"kind\":\"message\",\"role\":\"assistant\""),
        |_| Ok(()),
    )?;
    let block = match kind {
        StepKind::Text => "text",
        StepKind::Thinking => "thinking",
        StepKind::Function => "function",
    };
    emitter.emit(
        owner,
        Kind::BlockStart,
        scope,
        |e| {
            e.bytes(b",\"kind\":")?;
            e.string(block)
        },
        |e| {
            e.bytes(PROTOCOL)?;
            // As for any call, the message around it gets no content.
            let call_only = kind == StepKind::Function;
            e.bytes(if call_only { b",\"call_only\":true" } else { b"" })
        },
    )?;
    Ok(())
}

/// A thought signature: Gemini's, carried to clients that take Gemini signatures.
pub(super) fn emit_signature(
    emitter: &mut Emitter,
    owner: &mut Writer,
    scope: Scope,
    signature: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
) -> Result<()> {
    emitter.emit(
        owner,
        Kind::ReasoningSignature,
        scope,
        |e| {
            e.bytes(b",\"kind\":\"gemini\",\"final\":true,\"fragment\":")?;
            signature(e)
        },
        |_| Ok(()),
    )?;
    Ok(())
}

/// A call's thought signature. An upstream may state it at the call's start and again in deltas;
/// one equal to what the call already `held` adds nothing.
pub(super) fn emit_call_signature(
    emitter: &mut Emitter,
    owner: &mut Writer,
    scope: Scope,
    held: &mut CallSignature,
    signature: &[u8],
) -> Result<()> {
    if held.bytes == signature {
        return Ok(());
    }
    let len = held.bytes.len().checked_add(signature.len()).ok_or(Error::Limit)?;
    held.permit.resize(len.checked_mul(2).ok_or(Error::Limit)?)?;
    held.bytes.extend_from_slice(signature);
    let signature = utf8(signature)?;
    emit_signature(emitter, owner, scope, |e| e.string(signature))
}

fn emit_tool_start(
    emitter: &mut Emitter,
    owner: &mut Writer,
    scope: Scope,
    Call { doc, name, id, .. }: Call<'_>,
    identity: Option<&Identity>,
    antigravity: bool,
    fallback_id: &[u8],
) -> Result<()> {
    emitter.emit(
        owner,
        Kind::ToolStart,
        scope,
        |e| {
            if let Some(identity) = identity {
                e.bytes(if identity.custom {
                    b",\"kind\":\"custom\",\"arguments_format\":\"text\",\"name\":"
                } else {
                    b",\"kind\":\"function\",\"arguments_format\":\"json\",\"name\":"
                })?;
                e.string(utf8(&identity.name)?)?;
                if !identity.namespace.is_empty() {
                    e.bytes(b",\"namespace\":")?;
                    e.string(utf8(&identity.namespace)?)?;
                }
                return Ok(());
            }
            e.bytes(b",\"kind\":\"function\",\"arguments_format\":\"json\",\"name\":")?;
            match name {
                Some(n) => tool_name(doc, n, antigravity, e),
                None => e.string(""),
            }
        },
        |e| {
            e.bytes(b",\"source\":{\"protocol\":\"interactions\",\"ids\":{")?;
            if let Some(id) = id {
                e.bytes(b"\"id\":")?;
                doc.write(id, e)?;
            } else if !fallback_id.is_empty() {
                e.bytes(b"\"id\":")?;
                e.string(utf8(fallback_id)?)?;
            }
            e.bytes(b"}}")
        },
    )?;
    Ok(())
}
