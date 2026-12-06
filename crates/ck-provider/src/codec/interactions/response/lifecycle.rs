use super::{
    PROTOCOL, State, USAGE_FIELDS, USAGE_PATHS, argument_bytes, contains_ignore_case, count_of, error_status, first,
    first_code, first_nonblank, members, path, step_index, uncached_input, write_synthetic,
};
use crate::boundary::mapped;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    event::{Kind, Scope},
    gemini, json,
    source::Source,
    sse,
};
use ck_stream::Writer;

impl State {
    pub(super) fn sse(&mut self, owner: &mut Writer, source: &Source, event: &sse::Event) -> Result<()> {
        // Nothing follows the completion or a failure.
        if self.terminal || self.finished {
            return Ok(());
        }
        if !event.has_data(source)? {
            if self.base.is_some() {
                self.emitter.emit(
                    owner,
                    Kind::Heartbeat,
                    Scope::default(),
                    |_| Ok(()),
                    |e| e.bytes(PROTOCOL),
                )?;
            }
            return Ok(());
        }
        let doc = match mapped(owner, |e| event.write_data(source, |bytes| e.bytes(bytes))) {
            Ok(doc) => doc,
            // Go parsed each payload with gjson and skipped what was not JSON (`[DONE]`).
            Err(error) if json::not_json(&error) || matches!(error, Error::Schema) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !matches!(doc.node(doc.root())?.value, Value::Object) {
            return Ok(());
        }
        self.event(owner, &doc)
    }

    /// One Interactions stream event.
    fn event(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        let root = doc.root();
        let interaction = doc.member(root, "interaction")?;
        let Some(kind) = doc.member(root, "event_type")? else {
            return self.opaque(owner, doc);
        };
        let is = |value: &str| doc.string_is(kind, value).unwrap_or(false);
        match () {
            () if is("interaction.created") => self.identify(owner, doc, interaction, root),
            () if is("step.start") => {
                self.ensure_started(owner)?;
                let index = step_index(doc, root)?;
                let step = doc.member(root, "step")?;
                self.step_start(owner, doc, index, step)
            }
            () if is("step.delta") => {
                self.ensure_started(owner)?;
                let index = step_index(doc, root)?;
                self.step_delta(owner, doc, index, root)
            }
            () if is("step.stop") => {
                let index = step_index(doc, root)?;
                let step = doc.member(root, "step")?;
                let resolved = if let Some(step) = step {
                    self.resolve_pending(owner, doc, index, step)?
                } else {
                    None
                };
                if let Some(slot) = resolved.or_else(|| self.slot(index)) {
                    if let Some(step) = step {
                        self.check_patch_identity(slot, doc, step)?;
                    }
                    if self.steps[slot].custom.is_some()
                        && let Some(step) = step
                        && let Some(args) = doc.member(step, "arguments")?.or(doc.member(step, "args")?)
                    {
                        let bytes = argument_bytes(owner, doc, args)?;
                        self.finish_custom(owner, slot, Some(bytes))?;
                    }
                    self.close(owner, slot)?;
                }
                Ok(())
            }
            () if is("interaction.completed") || is("finish") => {
                self.identify(owner, doc, interaction, root)?;
                self.complete(owner, doc, interaction, root)
            }
            () if is("response.failed") || is("interaction.failed") => {
                self.ensure_started(owner)?;
                self.failed(owner, doc, interaction, root)
            }
            _ => self.opaque(owner, doc),
        }
    }

    /// One whole Interactions body: the interaction (nested or at the root) and its steps.
    pub(super) fn body(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        let root = doc.root();
        if !matches!(doc.node(root)?.value, Value::Object) {
            return Err(Error::Schema);
        }
        let nested = doc.member(root, "interaction")?;
        let interaction = nested.unwrap_or(root);
        self.identify(owner, doc, nested, root)?;
        if nested.is_none() && doc.member(root, "steps")?.is_none() && doc.member(root, "error")?.is_some() {
            return self.failed(owner, doc, None, root);
        }
        let steps = match doc.member(interaction, "steps")? {
            Some(steps) => Some(steps),
            None => doc.member(root, "steps")?,
        };
        // Go's gjson `ForEach` walked the values of an object as well as an array's items.
        if let Some(steps) = steps
            && matches!(doc.node(steps)?.value, Value::Array | Value::Object)
        {
            for (ordinal, step) in doc.children(steps)?.enumerate() {
                if matches!(doc.node(step)?.value, Value::Object) {
                    self.whole_step(owner, doc, ordinal as u64, step)?;
                }
            }
        }
        self.complete(owner, doc, nested, root)
    }

    fn ensure_started(&mut self, owner: &mut Writer) -> Result<()> {
        if self.base.is_none() {
            let empty = mapped(owner, |e| e.bytes(b"{}"))?;
            let root = empty.root();
            self.identify(owner, &empty, None, root)?;
        }
        Ok(())
    }

    /// Publishes the response start, or a base refresh when the event supplies an identity
    /// that differs from the published one: `id`, `model` and `environment_id` of the
    /// interaction (nested or at the root), else the published ones, else the stream id and an
    /// empty model.
    fn identify(&mut self, owner: &mut Writer, doc: &Document, interaction: Option<usize>, root: usize) -> Result<()> {
        let pick = |key: &str| -> Result<Option<usize>> {
            let nested = match interaction {
                Some(n) => path(doc, n, key)?,
                None => None,
            };
            first_nonblank(doc, &[nested, path(doc, root, key)?])
        };
        let environment = match pick("environment_id")? {
            Some(n) => Some(n),
            None => pick("environment.id")?,
        };
        let supplied = [pick("id")?, pick("model")?, environment];
        if let Some(base) = &self.base {
            let mut changed = false;
            for (canonical, node) in ["id", "model", "environment_id"].into_iter().zip(supplied) {
                if let Some(n) = node {
                    changed |= match base.member(base.root(), canonical)? {
                        Some(old) => !gemini::same(base, old, doc, n)?,
                        None => true,
                    };
                }
            }
            changed |= supplied[0].is_some() && self.synthetic[0] || supplied[1].is_some() && self.synthetic[1];
            if !changed {
                return Ok(());
            }
        }
        let previous = self.base.take();
        let stream_id = self.identity.stream_id;
        let base = mapped(owner, |e| {
            for ((canonical, node), fallback) in ["id", "model", "environment_id"].into_iter().zip(supplied).zip([
                Some(stream_id.as_str()),
                Some(""),
                None,
            ]) {
                let old = match &previous {
                    Some(base) => base.member(base.root(), canonical)?.map(|n| (base, n)),
                    None => None,
                };
                if node.is_none() && old.is_none() && fallback.is_none() {
                    continue;
                }
                e.bytes(if canonical == "id" { b"{" } else { b"," })?;
                e.string(canonical)?;
                e.bytes(b":")?;
                match (node, old, fallback) {
                    (Some(n), _, _) => doc.write(n, e)?,
                    (None, Some((base, n)), _) => base.write(n, e)?,
                    (None, None, Some(fallback)) => e.string(fallback)?,
                    (None, None, None) => {}
                }
            }
            e.bytes(b",\"created\":0}")
        })?;
        for (synthetic, node) in self.synthetic.iter_mut().zip(supplied) {
            *synthetic &= node.is_none();
        }
        let model = base.required(base.root(), "model")?;
        self.antigravity = contains_ignore_case(&base, model, "antigravity")?;
        self.emit_identity(owner, &base, previous.is_none())?;
        self.base = Some(base);
        Ok(())
    }

    fn emit_identity(&mut self, owner: &mut Writer, base: &Document, is_new: bool) -> Result<()> {
        let synthetic = self.synthetic;
        if is_new {
            self.emitter.emit(
                owner,
                Kind::ResponseStart,
                Scope::default(),
                |e| members(base, e),
                |e| {
                    e.bytes(PROTOCOL)?;
                    write_synthetic(synthetic, true, e)
                },
            )?;
        } else {
            self.emitter.emit(
                owner,
                Kind::Chunk,
                Scope::default(),
                |e| {
                    members(base, e)?;
                    e.bytes(b",\"object\":\"chat.completion.chunk\",\"choices\":[]")
                },
                |e| {
                    e.bytes(PROTOCOL)?;
                    write_synthetic(synthetic, true, e)
                },
            )?;
        }
        Ok(())
    }

    /// `interaction.completed` / `finish`, or the end of a body: open steps close, then the
    /// finish chunk and the usage snapshot. Go's reason: `content_filter`; `length` for an
    /// incomplete interaction or a `length`/`max_tokens` finish; else `tool_calls` after a
    /// call, else `stop`.
    fn complete(&mut self, owner: &mut Writer, doc: &Document, interaction: Option<usize>, root: usize) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.ensure_started(owner)?;
        if !self.pending_calls.is_empty() {
            return Err(Error::Schema);
        }
        self.close_all(owner)?;
        let pick = |key: &str| -> Result<Option<usize>> {
            let nested = match interaction {
                Some(n) => doc.member(n, key)?,
                None => None,
            };
            first_nonblank(doc, &[nested, doc.member(root, key)?])
        };
        let status = pick("status")?;
        let native = pick("finish_reason")?;
        let reason = if native.is_some_and(|n| doc.string_is(n, "content_filter").unwrap_or(false)) {
            "content_filter"
        } else if status.is_some_and(|n| doc.string_is(n, "incomplete").unwrap_or(false))
            || native.is_some_and(|n| {
                doc.string_is(n, "length").unwrap_or(false) || doc.string_is(n, "max_tokens").unwrap_or(false)
            })
        {
            "length"
        } else if self.saw_tool {
            "tool_calls"
        } else {
            "stop"
        };
        let scope = Scope {
            choice_index: Some(0),
            ..Scope::default()
        };
        self.finish_chunk(owner, scope, |e| e.bytes(b"{}"), Some(reason), native.map(|n| (doc, n)))?;
        self.finished = true;
        let usage = first(doc, root, USAGE_PATHS)?;
        if let Some(usage) = usage
            && matches!(doc.node(usage)?.value, Value::Object)
        {
            self.usage(owner, doc, usage)?;
        }
        Ok(())
    }

    fn usage(&mut self, owner: &mut Writer, doc: &Document, usage: usize) -> Result<()> {
        let mut counts = [None; 6];
        for (count, (_, names)) in counts.iter_mut().zip(USAGE_FIELDS) {
            if let Some(n) = first(doc, usage, names)? {
                *count = count_of(doc, n)?;
            }
        }
        let uncached = uncached_input(doc, usage)?;
        // Interactions reports thought tokens apart from the output and counts both in the
        // total; the canonical output is inclusive (docs/INTERNAL-STREAM.md §3.5), so the
        // reasoning count joins a reported output.
        if let (Some(output), Some(reasoning)) = (counts[1], counts[5]) {
            counts[1] = Some(output.checked_add(reasoning).ok_or(Error::Schema)?);
        }
        // An unreported total derives from known input and output (§3.5), as Go's Gemini
        // pair derived `totalTokenCount`.
        let derived = counts[2].is_none() && counts[0].is_some() && counts[1].is_some();
        if derived {
            counts[2] = counts[0].zip(counts[1]).map(|(i, o)| i.saturating_add(o));
        }
        self.emitter.emit(
            owner,
            Kind::Usage,
            Scope::default(),
            |e| {
                e.bytes(b",\"usage\":{\"final\":true")?;
                for ((canonical, _), count) in USAGE_FIELDS.iter().zip(counts) {
                    if let Some(count) = count {
                        e.bytes(b",")?;
                        e.string(canonical)?;
                        e.bytes(b":")?;
                        e.unsigned(count)?;
                    }
                }
                if let Some(uncached) = uncached {
                    e.bytes(b",\"input_uncached_tokens\":")?;
                    e.unsigned(uncached)?;
                }
                if derived {
                    e.bytes(b",\"derived\":[\"total_tokens\"]")?;
                }
                e.bytes(b",\"native\":{\"protocol\":\"interactions\",\"value\":")?;
                doc.write(usage, e)?;
                e.bytes(b"}}")
            },
            |_| Ok(()),
        )?;
        Ok(())
    }

    /// `response.failed` / `interaction.failed`, or a body with only an `error`: the attempt
    /// fails with the status the native code stands for (Go's `mapInteractionsErrorToGemini`),
    /// and the record keeps the native type. The upstream message never passes.
    fn failed(&mut self, owner: &mut Writer, doc: &Document, interaction: Option<usize>, root: usize) -> Result<()> {
        let error = match doc.member(root, "error")? {
            Some(n) => Some(n),
            None => match interaction {
                Some(n) => doc.member(n, "error")?,
                None => None,
            },
        };
        let error = error.filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Object)));
        let code = match error {
            Some(error) => first_code(
                doc,
                &[
                    doc.member(error, "code")?,
                    doc.member(root, "code")?,
                    doc.member(error, "status")?,
                ],
            )?,
            None => first_code(doc, &[doc.member(root, "code")?])?,
        };
        let status = match code {
            Some(n) => error_status(doc, n)?,
            None => 500,
        };
        let kind = match error {
            Some(error) => first_nonblank(doc, &[doc.member(error, "type")?])?,
            None => None,
        };
        self.close_all(owner)?;
        self.emitter.emit(
            owner,
            Kind::Error,
            Scope::default(),
            |e| {
                e.bytes(b",\"code\":")?;
                match kind {
                    Some(n) => doc.write(n, e)?,
                    None => e.string("api_error")?,
                }
                e.bytes(b",\"status\":")?;
                e.unsigned(status)?;
                e.bytes(b",\"message\":\"Response failed\",\"scope\":\"upstream\"")?;
                if let Some(n) = kind {
                    e.bytes(b",\"type\":")?;
                    doc.write(n, e)?;
                }
                Ok(())
            },
            |_| Ok(()),
        )?;
        self.terminal = true;
        Ok(())
    }

    /// An event Go did not read travels whole as `interactions.event`.
    fn opaque(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        self.ensure_started(owner)?;
        self.emitter.emit(
            owner,
            Kind::Opaque,
            Scope::default(),
            |e| {
                e.bytes(b",\"name\":\"interactions.event\",\"format\":\"json\",\"value\":")?;
                doc.write(doc.root(), e)
            },
            |e| e.bytes(PROTOCOL),
        )?;
        Ok(())
    }
}
