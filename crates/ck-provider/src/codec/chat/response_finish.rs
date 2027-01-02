use super::*;

impl State {
    /// Whether `finish` says the answer was cut short.
    fn truncating(&self, doc: &Document, finish: usize) -> Result<bool> {
        Ok((self.glm && doc.string_is(finish, "network_error")?)
            || doc.string_is(finish, "length")?
            || doc.string_is(finish, "content_filter")?)
    }

    /// Whether a call of this choice still awaits argument parts: a function call has none yet,
    /// or they are an unfinished JSON value, and `finish` did not cut the answer short. Such a
    /// choice stays open, so the parts reach the client before the calls end.
    fn arguments_follow(&self, doc: &Document, finish: usize, position: usize) -> Result<bool> {
        let open = self.choices[position].tools.iter().any(|tool| match &tool.parser {
            Some(parser) => parser.nodes().first().is_none_or(|node| node.span.end == 0),
            // No `arguments` member so far; arguments that are not JSON dropped their parser.
            None => !tool.custom && !tool.invalid,
        });
        Ok(open && !self.truncating(doc, finish)?)
    }

    pub(super) fn record_finish(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        choice: usize,
        position: usize,
        buffered: bool,
    ) -> Result<()> {
        let finish = doc.member(choice, "finish_reason")?;
        let Some(finish) = finish.filter(|&n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))) else {
            return if buffered { Err(Error::Truncated) } else { Ok(()) };
        };
        let native = doc
            .member(choice, "native_finish_reason")?
            .filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::String(_))));
        if !buffered && self.arguments_follow(doc, finish, position)? {
            self.choices[position].held_finish = Some(mapped_document(owner, |e| {
                e.bytes(b"{\"finish_reason\":")?;
                doc.write(finish, e)?;
                if let Some(native) = native {
                    e.bytes(b",\"native_finish_reason\":")?;
                    doc.write(native, e)?;
                }
                e.bytes(b"}")
            })?);
            Ok(())
        } else {
            self.finish_choice(owner, doc, finish, native, position)
        }
    }

    fn finish_choice(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        finish: usize,
        native: Option<usize>,
        position: usize,
    ) -> Result<()> {
        if !self.choices[position].audio.complete() {
            return Err(Error::Truncated);
        }
        let scope = self.scope(position);
        let incomplete = self.truncating(doc, finish)?;
        // Finish every parser before publishing any close for this choice. Arguments that are
        // not JSON still close: `tool.end` reports them with `valid_json: false`.
        for tool in self.choices[position].tools.iter_mut() {
            if let (Some(parser), Some(arguments)) = (&mut tool.parser, &tool.arguments)
                && let Err(error) = parser.finish(arguments)
                && !incomplete
                && !json::not_json(&error)
            {
                return Err(error);
            }
        }
        if let Some(audio) = &mut self.choices[position].audio_output {
            audio.finish(&mut self.emitter, owner)?;
        }
        self.close_tools(owner, position, scope, incomplete, doc.string_is(finish, "length")?)?;
        for (block, opened) in self.choices[position].blocks.iter_mut().enumerate() {
            if *opened {
                let mut block_scope = scope;
                block_scope.block_index = Some(block as u64);
                self.emitter
                    .emit(owner, Kind::BlockEnd, block_scope, |_| Ok(()), |_| Ok(()))?;
                *opened = false;
            }
        }
        self.emitter.emit(
            owner,
            Kind::ItemEnd,
            scope,
            |e| {
                e.bytes(if incomplete {
                    b",\"status\":\"incomplete\""
                } else {
                    b",\"status\":\"completed\""
                })
            },
            |_| Ok(()),
        )?;
        self.emitter.emit(
            owner,
            Kind::Chunk,
            scope,
            |e| {
                base(self.base.as_ref().ok_or(Error::Schema)?, e)?;
                e.bytes(b",\"choices\":[{\"index\":")?;
                e.unsigned(scope.choice_index.ok_or(Error::Schema)?)?;
                e.bytes(b",\"delta\":{},\"finish_reason\":")?;
                doc.write(finish, e)?;
                e.bytes(b"}]")
            },
            |e| {
                e.bytes(b",\"native_finish_reason\":")?;
                doc.write(native.unwrap_or(finish), e)
            },
        )?;
        self.choices[position].finished = true;
        self.choices[position].held_finish = None;
        self.network_error |= self.glm && doc.string_is(finish, "network_error")?;
        Ok(())
    }
    /// Publishes ToolEnd for every call of a finishing choice and drops its argument parsers.
    fn close_tools(
        &mut self,
        owner: &mut Writer,
        position: usize,
        scope: Scope,
        incomplete: bool,
        output_limit: bool,
    ) -> Result<()> {
        let last = self.choices[position].tools.len().saturating_sub(1);
        for (index, tool) in self.choices[position].tools.iter_mut().enumerate() {
            let mut tool_scope = scope;
            tool_scope.tool_index = Some(tool.index);
            tool_scope.tool_call_id = Some(tool.id);
            let valid = if tool.invalid {
                Some(false)
            } else {
                tool.parser.as_ref().map(|parser| parser.is_finished())
            };
            let incomplete = if output_limit {
                // A closed object is a complete call even if the choice ran out of tokens.
                index == last
                    && !(valid == Some(true)
                        && tool
                            .parser
                            .as_ref()
                            .and_then(|parser| parser.nodes().first())
                            .is_some_and(|root| root.kind == json::Kind::Object))
            } else {
                incomplete
            };
            self.emitter.emit(
                owner,
                Kind::ToolEnd,
                tool_scope,
                |e| {
                    e.bytes(if incomplete {
                        b",\"status\":\"incomplete\""
                    } else {
                        b",\"status\":\"completed\""
                    })?;
                    if let Some(valid) = valid {
                        e.bytes(b",\"valid_json\":")?;
                        e.bytes(if valid { b"true" } else { b"false" })?;
                    }
                    Ok(())
                },
                |_| Ok(()),
            )?;
            tool.arguments = None;
            tool.parser = None;
        }
        Ok(())
    }
    pub(super) fn emit_usage(&mut self, owner: &mut Writer, final_snapshot: bool) -> Result<()> {
        for choice in self.choices.iter_mut() {
            let scope = Scope {
                choice_index: Some(choice.index),
                item_id: Some(choice.item),
                ..Scope::default()
            };
            choice.usage.emit(owner, &mut self.emitter, scope, final_snapshot)?;
        }
        self.usage
            .emit(owner, &mut self.emitter, Scope::default(), final_snapshot)?;
        Ok(())
    }
    /// Publishes Done; `record` is the terminal SSE record whose other fields Done keeps.
    pub(super) fn done(&mut self, owner: &mut Writer, record: Option<(&Source, &sse::Event)>) -> Result<()> {
        // No more parts follow: a held finish applies now.
        for position in 0..self.choices.len() {
            if let Some(finish) = self.choices[position].held_finish.take() {
                let root = finish.root();
                self.finish_choice(
                    owner,
                    &finish,
                    finish.required(root, "finish_reason")?,
                    finish.member(root, "native_finish_reason")?,
                    position,
                )?;
            }
        }
        if self.terminal || self.choices.is_empty() || self.choices.iter().any(|choice| !choice.finished) {
            return Err(Error::Truncated);
        }
        self.emit_usage(owner, true)?;
        let record = match record {
            Some((source, event)) if sse_metadata(source, event)? => Some((source, event)),
            _ => None,
        };
        self.emitter.emit(
            owner,
            Kind::Done,
            Scope::default(),
            |_| Ok(()),
            |e| match record {
                Some((source, event)) => sse_provenance("chat", source, event, e),
                None => Ok(()),
            },
        )?;
        self.terminal = true;
        Ok(())
    }
}
