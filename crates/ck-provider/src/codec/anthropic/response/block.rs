use super::*;

impl State {
    /// Position of the block with wire index `index`; indices are unique per response.
    fn position(&self, index: u64) -> Result<Option<usize>> {
        self.positions.find(self.positions.hash(index), |position| {
            Ok(self.blocks[position].index == index)
        })
    }
    /// Lists the block just pushed at `position` in the lookup indexes.
    fn listed(&mut self, owner: &mut Writer, position: usize) -> Result<()> {
        let hash = self.positions.hash(self.blocks[position].index);
        self.positions.insert(owner, hash, position)?;
        if let Some(source) = &self.blocks[position].source_id {
            let hash = text_hash(&self.tool_ids, source, source.root())?;
            self.tool_ids.insert(owner, hash, position)?;
        }
        Ok(())
    }
    fn open(&self, index: u64) -> Result<usize> {
        self.position(index)?
            .filter(|&position| self.blocks[position].open)
            .ok_or(Error::Schema)
    }
    pub(super) fn block_start(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        node: usize,
        index: u64,
        whole: bool,
        origin: Origin<'_>,
    ) -> Result<()> {
        if self.position(index)?.is_some() {
            return Err(Error::Schema);
        }
        let kind = block_kind(doc, node)?;
        let tool = matches!(kind, "function" | "server");
        let scope = self.block_scope(doc, node, kind, index)?;
        if tool {
            self.next_tool += 1;
        }
        self.emitter.emit(
            owner,
            Kind::BlockStart,
            scope,
            |e| {
                e.bytes(b",\"kind\":")?;
                e.string(kind)?;
                e.bytes(b",\"attributes\":")?;
                if kind == "opaque" {
                    return e.bytes(b"{}");
                }
                let skip: &[&str] = match kind {
                    "text" => &["text", "citations"],
                    "thinking" => &["thinking", "signature"],
                    "redacted" => &["data"],
                    "function" | "server" => &["input", "id", "name"],
                    "tool_result" => &["content", "tool_use_id", "is_error"],
                    _ => &[],
                };
                object(doc, node, skip, e)
            },
            |e| block_origin(origin, tool, e),
        )?;
        let (input, initial) = if tool {
            (
                self.tool_start(owner, doc, node, kind, scope)?,
                doc.member(node, "input")?,
            )
        } else {
            (None, None)
        };
        let position = self.blocks.push(Block {
            index,
            scope,
            kind,
            open: true,
            arguments: if tool {
                Some((Source::new(owner)?, json::Scanner::new(owner, u64::MAX)?))
            } else {
                None
            },
            initial: initial
                .filter(|_| !whole)
                .map(|n| mapped(owner, |e| doc.write(n, e)))
                .transpose()?,
            input,
            fragments: false,
            web_search: is(doc, node, "type", "server_tool_use")? && is(doc, node, "name", "web_search")?,
            signature_final: None,
            source_id: if tool {
                Some(mapped(owner, |e| doc.write(doc.required(node, "id")?, e))?)
            } else {
                None
            },
        })?;
        self.listed(owner, position)?;
        self.block_content(owner, doc, node, kind, scope, whole)?;
        if whole && let Some(input) = initial {
            self.arguments(owner, index, doc, input, false, None)?;
        }
        Ok(())
    }
    /// Scope of a new block: tool blocks take the next tool index, and a server tool result
    /// joins the scope of the tool block whose id it names.
    fn block_scope(&self, doc: &Document, node: usize, kind: &str, index: u64) -> Result<Scope> {
        let tool = matches!(kind, "function" | "server");
        let result_scope = if kind == "tool_result" {
            let id = doc.required(node, "tool_use_id")?;
            let matched = self.tool_ids.find(text_hash(&self.tool_ids, doc, id)?, |position| {
                let source = self.blocks[position].source_id.as_ref().ok_or(Error::Schema)?;
                equal_text(source, source.root(), doc, id)
            })?;
            Some(self.blocks[matched.ok_or(Error::Schema)?].scope)
        } else {
            None
        };
        Ok(Scope {
            block_index: Some(index),
            tool_index: if tool {
                Some(self.next_tool)
            } else {
                result_scope.and_then(|s| s.tool_index)
            },
            tool_call_id: if tool {
                Some(media::local_id(b't', self.next_tool)?)
            } else {
                result_scope.and_then(|s| s.tool_call_id)
            },
            ..self.scope()?
        })
    }
    fn tool_start(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        node: usize,
        kind: &str,
        scope: Scope,
    ) -> Result<Option<CustomInput>> {
        let name = doc.required(node, "name")?;
        string(doc, name)?;
        let id = doc.required(node, "id")?;
        string(doc, id)?;
        let client = if kind == "function" && !self.tools.is_empty() {
            self.tools.by_wire(&text(doc, name)?)
        } else {
            None
        };
        let input = client.filter(|tool| tool.custom).map(|_| CustomInput::default());
        // An MCP server name is the call's namespace, as in request history.
        let namespace = if is(doc, node, "type", "mcp_tool_use")? {
            let namespace = doc.required(node, "server_name")?;
            string(doc, namespace)?;
            Some(namespace)
        } else {
            None
        };
        self.emitter.emit(
            owner,
            Kind::ToolStart,
            scope,
            |e| {
                e.bytes(b",\"kind\":")?;
                if input.is_some() {
                    e.bytes(br#""custom","arguments_format":"text","name":"#)?;
                } else {
                    e.string(kind)?;
                    e.bytes(br#","arguments_format":"json","name":"#)?;
                }
                if let Some(tool) = client {
                    e.string(&tool.name)?;
                    if !tool.namespace.is_empty() {
                        e.bytes(b",\"namespace\":")?;
                        e.string(&tool.namespace)?;
                    }
                } else {
                    doc.write(name, e)?;
                }
                if let Some(namespace) = namespace {
                    e.bytes(b",\"namespace\":")?;
                    doc.write(namespace, e)?;
                }
                Ok(())
            },
            |e| {
                e.bytes(b",\"source\":{\"protocol\":\"anthropic\",\"ids\":{\"id\":")?;
                doc.write(id, e)?;
                e.bytes(b"}}")
            },
        )?;
        Ok(input)
    }
    /// Publishes the content a block start carries: text, thinking and its signature, redacted
    /// data, a server tool result, an opaque block or text citations.
    fn block_content(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        node: usize,
        kind: &str,
        scope: Scope,
        whole: bool,
    ) -> Result<()> {
        if matches!(kind, "text" | "thinking") {
            let (field, target) = if kind == "text" {
                ("text", "content")
            } else {
                ("thinking", "reasoning_content")
            };
            if let Some(value) = doc.member(node, field)? {
                self.chunk(owner, scope, doc, value, target, None)?;
            }
        }
        if kind == "thinking"
            && let Some(signature) = doc.member(node, "signature")?
        {
            self.signature(owner, scope, doc, signature, whole, None)?;
        }
        if kind == "redacted" {
            let data = doc.required(node, "data")?;
            string(doc, data)?;
            self.emitter.emit(
                owner,
                Kind::ReasoningRedacted,
                scope,
                |e| {
                    e.bytes(b",\"data\":")?;
                    doc.write(data, e)
                },
                |_| Ok(()),
            )?;
        }
        if kind == "tool_result" {
            self.tool_result(owner, doc, node, scope)?;
        }
        if kind == "opaque" {
            self.emitter.emit(
                owner,
                Kind::Opaque,
                scope,
                |e| {
                    e.bytes(b",\"format\":\"json\",\"value\":")?;
                    doc.write(node, e)
                },
                |e| e.bytes(b",\"source\":{\"protocol\":\"anthropic\",\"event\":\"content_block\"}"),
            )?;
        }
        if kind == "text"
            && let Some(citations) = doc.member(node, "citations")?
        {
            self.emitter.emit(
                owner,
                Kind::Annotation,
                scope,
                |e| {
                    e.bytes(b",\"kind\":\"citations\",\"value\":")?;
                    doc.write(citations, e)
                },
                |_| Ok(()),
            )?;
        }
        Ok(())
    }
    fn tool_result(&mut self, owner: &mut Writer, doc: &Document, node: usize, scope: Scope) -> Result<()> {
        self.emitter.emit(
            owner,
            Kind::ToolResult,
            scope,
            |e| {
                e.bytes(b",\"value\":")?;
                doc.write(doc.required(node, "content")?, e)?;
                member(doc, node, "is_error", e)
            },
            |e| {
                e.bytes(b",\"source\":{\"protocol\":\"anthropic\",\"ids\":{\"tool_use_id\":")?;
                doc.write(doc.required(node, "tool_use_id")?, e)?;
                e.bytes(b"}}")
            },
        )?;
        Ok(())
    }
    pub(super) fn delta(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        delta: usize,
        index: u64,
        origin: (&Source, &sse::Event),
    ) -> Result<()> {
        let block = &self.blocks[self.open(index)?];
        let scope = block.scope;
        if is(doc, delta, "type", "text_delta")? && block.kind == "text" {
            self.chunk(owner, scope, doc, doc.required(delta, "text")?, "content", Some(origin))
        } else if is(doc, delta, "type", "thinking_delta")? && block.kind == "thinking" {
            self.chunk(
                owner,
                scope,
                doc,
                doc.required(delta, "thinking")?,
                "reasoning_content",
                Some(origin),
            )
        } else if is(doc, delta, "type", "signature_delta")? && block.kind == "thinking" {
            self.signature(
                owner,
                scope,
                doc,
                doc.required(delta, "signature")?,
                false,
                Some(origin),
            )
        } else if is(doc, delta, "type", "input_json_delta")? && block.arguments.is_some() {
            self.arguments(
                owner,
                index,
                doc,
                doc.required(delta, "partial_json")?,
                true,
                Some(origin),
            )
        } else if is(doc, delta, "type", "citations_delta")? {
            self.emitter.emit(
                owner,
                Kind::Annotation,
                scope,
                |e| {
                    e.bytes(b",\"kind\":\"citation\",\"value\":")?;
                    doc.write(doc.required(delta, "citation")?, e)
                },
                |e| delta_origin(doc, Some(origin), "citation", e),
            )?;
            Ok(())
        } else if ["text_delta", "thinking_delta", "signature_delta", "input_json_delta"]
            .iter()
            .try_fold(false, |known, kind| {
                Ok::<_, Error>(known || is(doc, delta, "type", kind)?)
            })?
        {
            Err(Error::Schema)
        } else {
            self.emitter.emit(
                owner,
                Kind::Opaque,
                scope,
                |e| {
                    e.bytes(b",\"format\":\"json\",\"value\":")?;
                    doc.write(doc.root(), e)
                },
                |e| provenance(origin.0, origin.1, e),
            )?;
            Ok(())
        }
    }
    fn chunk(
        &mut self,
        owner: &mut Writer,
        scope: Scope,
        doc: &Document,
        value: usize,
        field: &'static str,
        origin: Option<(&Source, &sse::Event)>,
    ) -> Result<()> {
        string(doc, value)?;
        let base = self.base.as_ref().ok_or(Error::Schema)?;
        self.emitter.emit(
            owner,
            Kind::Chunk,
            scope,
            |e| {
                base_fields(base, e)?;
                e.bytes(b",\"choices\":[{\"index\":0,\"delta\":{")?;
                e.string(field)?;
                e.bytes(b":")?;
                doc.write(value, e)?;
                e.bytes(b"},\"finish_reason\":null}]")
            },
            |e| delta_origin(doc, origin, if field == "content" { "text" } else { "thinking" }, e),
        )?;
        Ok(())
    }
    fn signature(
        &mut self,
        owner: &mut Writer,
        scope: Scope,
        doc: &Document,
        value: usize,
        final_fragment: bool,
        origin: Option<(&Source, &sse::Event)>,
    ) -> Result<()> {
        string(doc, value)?;
        let position = self.position(scope.block_index.ok_or(Error::Schema)?)?;
        let block = &mut self.blocks[position.ok_or(Error::Schema)?];
        block.signature_final = Some(final_fragment);
        self.emitter.emit(
            owner,
            Kind::ReasoningSignature,
            scope,
            |e| {
                e.bytes(b",\"kind\":\"anthropic\",\"fragment\":")?;
                doc.write(value, e)?;
                e.bytes(if final_fragment {
                    b",\"final\":true"
                } else {
                    b",\"final\":false"
                })
            },
            |e| delta_origin(doc, origin, "signature", e),
        )?;
        Ok(())
    }
    fn arguments(
        &mut self,
        owner: &mut Writer,
        index: u64,
        doc: &Document,
        value: usize,
        fragment: bool,
        origin: Option<(&Source, &sse::Event)>,
    ) -> Result<()> {
        let position = self.open(index)?;
        // The API opens every tool_use with an empty fragment, which carries no JSON to scan.
        if fragment && doc.string_is(value, "")? {
            return Ok(());
        }
        let block = &mut self.blocks[position];
        let (source, parser) = block.arguments.as_mut().ok_or(Error::Schema)?;
        let lease = encode::scratch(owner, |e| {
            if fragment {
                let mut chars = doc.chars(value)?;
                while let Some(c) = chars.next_scalar()? {
                    e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
                }
                Ok(())
            } else {
                doc.write(value, e)
            }
        })?;
        source.push_scratch(lease)?;
        parser.advance(source)?;
        block.fragments = true;
        block.initial = None;
        let freeform = match &mut block.input {
            Some(input) if fragment => Some(input.push(&text(doc, value)?)),
            Some(_) => Some(text(doc, doc.required(value, "input")?)?),
            None => None,
        };
        if freeform.as_ref().is_some_and(String::is_empty) {
            return Ok(());
        }
        let scope = block.scope;
        let base = self.base.as_ref().ok_or(Error::Schema)?;
        self.emitter.emit(
            owner,
            Kind::Chunk,
            scope,
            |e| {
                base_fields(base, e)?;
                e.bytes(b",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":")?;
                e.unsigned(scope.tool_index.ok_or(Error::Schema)?)?;
                e.bytes(b",\"function\":{\"arguments\":")?;
                if let Some(input) = &freeform {
                    e.string(input)?;
                } else if fragment {
                    doc.write(value, e)?;
                } else {
                    e.quoted_json(|e| doc.write(value, e))?;
                }
                e.bytes(b"}}]},\"finish_reason\":null}]")
            },
            |e| delta_origin(doc, origin, "partial_json", e),
        )?;
        Ok(())
    }
    pub(super) fn block_stop(&mut self, owner: &mut Writer, index: u64, cut: bool, origin: Origin<'_>) -> Result<()> {
        let position = self.open(index)?;
        if !self.blocks[position].fragments
            && let Some(initial) = self.blocks[position].initial.take()
            && !(cut && empty_object(&initial)?)
        {
            self.arguments(owner, index, &initial, initial.root(), false, None)?;
        }
        let block = &mut self.blocks[position];
        if let Some((source, parser)) = &mut block.arguments {
            let invalid = if block.fragments {
                match parser.finish(source) {
                    Ok(()) if parser.pending_node(source, 0)?.kind == json::Kind::Object => None,
                    Ok(()) => return Err(Error::Schema),
                    // Only the stop reason can confirm that the last tool was cut short.
                    Err(error @ Error::Truncated) if block.web_search => Some(error),
                    Err(error @ (Error::Truncated | Error::Json)) if block.kind == "function" => Some(error),
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let truncated = invalid.is_some() || (cut && !block.fragments);
            self.truncated_tool = invalid;
            self.emitter.emit(
                owner,
                Kind::ToolEnd,
                block.scope,
                |e| {
                    e.bytes(if truncated {
                        b",\"status\":\"incomplete\",\"valid_json\":false"
                    } else if cut {
                        b",\"status\":\"incomplete\""
                    } else if block.fragments && block.input.is_none() {
                        b",\"status\":\"completed\",\"valid_json\":true"
                    } else {
                        b",\"status\":\"completed\""
                    })
                },
                |e| {
                    // Reuse the parsed arguments so clients need not join and parse the deltas again.
                    if !cut
                        && !truncated
                        && block.web_search
                        && block.fragments
                        && let Some(query) = parser.member(source, 0, "query")?
                        && let node = parser.pending_node(source, query)?
                        && node.kind == json::Kind::String
                    {
                        e.bytes(br#","web_search_query":"#)?;
                        e.span(source, node.span)?;
                    }
                    Ok(())
                },
            )?;
        }
        if block.signature_final == Some(false) {
            self.emitter.emit(
                owner,
                Kind::ReasoningSignature,
                block.scope,
                |e| e.bytes(b",\"kind\":\"anthropic\",\"fragment\":\"\",\"final\":true"),
                |_| Ok(()),
            )?;
            block.signature_final = Some(true);
        }
        self.emitter.emit(
            owner,
            Kind::BlockEnd,
            block.scope,
            |_| Ok(()),
            |e| event_origin(origin, "content_block_stop", &["type", "index"], e),
        )?;
        block.open = false;
        block.arguments = None;
        block.input = None;
        block.initial = None;
        Ok(())
    }
}

/// Hash of a string node's scalars under `index`'s keys, whatever its storage form.
fn text_hash(index: &Index, doc: &Document, node: usize) -> Result<u64> {
    use std::hash::Hasher;
    let mut hasher = index.hasher();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        hasher.write_u32(c.into());
    }
    Ok(hasher.finish())
}

/// The `x_ck` members of a block start: its origin, and that a tool block is `call_only`, since a
/// call gives a Responses message nothing to show.
fn block_origin(origin: Origin<'_>, tool: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    event_origin(origin, "content_block_start", &["type", "index", "content_block"], e)?;
    e.bytes(if tool { b",\"call_only\":true" } else { b"" })
}

/// Canonical kind of a native content block.
fn block_kind(doc: &Document, node: usize) -> Result<&'static str> {
    Ok(if is(doc, node, "type", "text")? {
        "text"
    } else if is(doc, node, "type", "thinking")? {
        "thinking"
    } else if is(doc, node, "type", "redacted_thinking")? {
        "redacted"
    } else if is(doc, node, "type", "tool_use")? {
        "function"
    } else if is(doc, node, "type", "server_tool_use")? || is(doc, node, "type", "mcp_tool_use")? {
        "server"
    } else if server_result(doc, node)? {
        "tool_result"
    } else {
        "opaque"
    })
}
