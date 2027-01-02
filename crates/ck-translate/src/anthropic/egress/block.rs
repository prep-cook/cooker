use super::*;
use ck_provider::codec::identity::{answer_id, source_call};

impl Egress {
    pub(super) fn block_start(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        if self.finish.is_some() {
            return Err(Error::Schema);
        }
        let item = local(&doc, doc.required(x, "item_id")?)?;
        let canonical = doc.unsigned(doc.required(x, "block_index")?)?;
        let hash = self.named.hash((item.as_str(), canonical));
        let found = self.named.find(hash, |position| {
            let b = &self.blocks[position];
            Ok(b.item == item && b.canonical == canonical)
        })?;
        if found.is_some() {
            return Err(Error::Schema);
        }
        let anthropic = from(&doc, x, "anthropic")?;
        let native = block_type(&doc, anthropic)?;
        let mut body = mapped(owner, |e| {
            if anthropic && let Some(attrs) = doc.member(root, "attributes")? {
                object(&doc, attrs, &["type"], e)
            } else {
                e.bytes(b"{}")
            }
        })?;
        let body_root = body.root();
        if anthropic
            && matches!(native, "tool_result" | "server_tool_use")
            && let Some(attrs) = doc.member(root, "attributes")?
            && let Some(kind) = doc.member(attrs, "type")?
        {
            let from = body.absorb(mapped(owner, |e| doc.write(kind, e))?)?;
            copy_value(&mut body, body_root, "type", from)?;
        } else {
            body.set(body_root, "type", Value::Text(native))?;
        }
        if matches!(native, "text" | "thinking") {
            text_fields(&mut body, native)?;
        }
        let index = self.blocks.push(Block {
            item,
            canonical,
            index: 0,
            document: body,
            strings: Pieces::new(owner)?,
            open: true,
            started: false,
            tool: None,
            explicit_block: true,
            responses_text: native == "text" && from(&doc, x, "responses")?,
            start_origin: Some(doc),
            text: matches!(native, "text" | "thinking").then_some(native),
            next_text: None,
        })?;
        self.listed(owner, index)?;
        // A text block starts with its first content, so an empty one is never written.
        if native == "thinking" {
            self.start_block(owner, index, output)?;
        }
        Ok(())
    }
    pub(super) fn tool_start(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let index = self.find_or_tool(owner, &doc, x)?;
        if self.blocks[index].tool.is_some() {
            return Err(Error::Schema);
        }
        let tool = doc.unsigned(doc.required(x, "tool_index")?)?;
        self.blocks[index].tool = Some(tool);
        let hash = self.tools.hash(tool);
        self.tools.insert(owner, hash, index)?;
        let block = &mut self.blocks[index];
        let body = &mut block.document;
        let from = body.absorb(doc)?;
        let x = body.required(from, "x_ck")?;
        if let Some(id) = source_call(body, x)? {
            copy_value(body, body.root(), "id", id)?;
        } else {
            let id = local(body, body.required(x, "tool_call_id")?)?;
            body.set_id(body.root(), "id", answer_id("toolu_", self.identity.request_id, id)?)?;
        }
        let name = body.required(from, "name")?;
        copy_value(body, body.root(), "name", name)?;
        if is(body, from, "kind", "server")? && is(body, body.root(), "type", "tool_use")? {
            body.set(body.root(), "type", Value::Text("server_tool_use"))?;
        }
        if !is(body, from, "arguments_format", "json")? {
            return Err(Error::Unsupported);
        }
        // Native blocks start with an empty input; `tool_end` replaces it with the parsed JSON.
        if body.member(body.root(), "input")?.is_none() {
            body.set(body.root(), "input", Value::Object)?;
        }
        self.start_block(owner, index, output)?;
        Ok(())
    }
    pub(super) fn signature(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        kind: Kind,
        choice: Option<u64>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let index = if is(&doc, root, "kind", "responses_encrypted")? {
            let Some(index) = self.reasoning_block(&doc, x)? else {
                return Ok(());
            };
            if doc.string_is(doc.required(root, "fragment")?, "")? {
                return Ok(());
            }
            index
        } else if is(&doc, root, "kind", "anthropic")? {
            self.find(&doc, x)?
        } else {
            self.drop_event(
                kind,
                choice,
                "foreign encrypted or signed reasoning has no Anthropic carrier",
            );
            return Ok(());
        };
        self.fragment(
            owner,
            &doc,
            doc.required(root, "fragment")?,
            index,
            ("signature", "signature_delta"),
            output,
        )?;
        Ok(())
    }
    pub(super) fn tool_result(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let index = self.find(&doc, x)?;
        let body = &mut self.blocks[index].document;
        let from = body.absorb(doc)?;
        copy_value(body, body.root(), "content", body.required(from, "value")?)?;
        if let Some(error) = body.member(from, "is_error")? {
            copy_value(body, body.root(), "is_error", error)?;
        }
        let x = body.required(from, "x_ck")?;
        let source = body.required(x, "source")?;
        let ids = body.required(source, "ids")?;
        copy_value(body, body.root(), "tool_use_id", body.required(ids, "tool_use_id")?)?;
        self.start_block(owner, index, output)?;
        Ok(())
    }
    pub(super) fn redacted(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let index = self.find(&doc, x)?;
        let body = &mut self.blocks[index].document;
        let from = body.absorb(doc)?;
        copy_value(body, body.root(), "data", body.required(from, "data")?)?;
        self.start_block(owner, index, output)?;
        Ok(())
    }
    pub(super) fn annotation(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        kind: Kind,
        choice: Option<u64>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let value = doc.required(root, "value")?;
        let many = is(&doc, root, "kind", "citations")?;
        if !many && !is(&doc, root, "kind", "citation")? {
            self.drop_event(kind, choice, "annotation has no native citation carrier");
            return Ok(());
        }
        // A citation cannot start an otherwise empty thinking block.
        let index = match self.reasoning_block(&doc, x)? {
            Some(index) if self.blocks[index].started => index,
            Some(_) => return Ok(()),
            None => self.find(&doc, x)?,
        };
        if self.blocks[index].responses_text {
            return self.hold_web_citation(owner, &doc, value, index);
        }
        if many {
            if self.mode == BodyMode::Buffered {
                let body = &mut self.blocks[index].document;
                if body.member(body.root(), "citations")?.is_none() {
                    body.set(body.root(), "citations", Value::Array)?;
                }
            }
            for citation in doc.children(value)? {
                self.citation(owner, &doc, citation, index, Some(x), output)?;
            }
        } else {
            self.citation(owner, &doc, value, index, Some(x), output)?;
        }
        Ok(())
    }
    pub(super) fn tool_end(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let index = self.find(&doc, x)?;
        let Block {
            document: body,
            strings,
            ..
        } = &mut self.blocks[index];
        strings.complete(owner, body)?;
        // The streamed deltas are already on the wire. A cut search keeps the empty input
        // in a buffered answer rather than pretending the fragments make a query.
        if let Some(fragments) = body.remove(body.root(), "partial_json")?
            && !(is(&doc, root, "status", "incomplete")?
                && is(body, body.root(), "type", "server_tool_use")?
                && is(body, body.root(), "name", "web_search")?)
        {
            let raw = encode::scratch(owner, |e| {
                for fragment in body.children(fragments)? {
                    let mut chars = body.chars(fragment)?;
                    while let Some(c) = chars.next_scalar()? {
                        e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
                    }
                }
                Ok(())
            })?;
            let input = body.import_json(owner, raw)?;
            body.remove(body.root(), "input")?;
            body.rename(input, "input")?;
            body.append(body.root(), input)?;
        }
        if !self.blocks[index].explicit_block {
            self.close_block(owner, index, None, output)?;
        }
        Ok(())
    }
    pub(super) fn find(&self, doc: &Document, x: usize) -> Result<usize> {
        let item = local(doc, doc.required(x, "item_id")?)?;
        if let Some(index) = doc.member(x, "block_index")? {
            let index = doc.unsigned(index)?;
            let hash = self.named.hash((item.as_str(), index));
            self.named
                .find(hash, |position| {
                    let b = &self.blocks[position];
                    Ok(b.item == item && b.canonical == index && b.open)
                })?
                .ok_or(Error::Schema)
        } else if let Some(tool) = doc.member(x, "tool_index")? {
            self.open_tool(Some(item), doc.unsigned(tool)?)
        } else {
            Err(Error::Schema)
        }
    }
    /// The first open block for tool index `tool`, within `item` when one is given.
    pub(super) fn open_tool(&self, item: Option<LocalId>, tool: u64) -> Result<usize> {
        self.tools
            .find(self.tools.hash(tool), |position| {
                let b = &self.blocks[position];
                Ok(item.is_none_or(|item| b.item == item) && b.tool == Some(tool) && b.open)
            })?
            .ok_or(Error::Schema)
    }
    /// Lists the block just pushed at `index` in the lookup indexes.
    fn listed(&mut self, owner: &mut Writer, index: usize) -> Result<()> {
        let (item, canonical, text) = {
            let b = &self.blocks[index];
            (b.item, b.canonical, b.text)
        };
        let hash = self.named.hash((item.as_str(), canonical));
        self.named.insert(owner, hash, index)?;
        let Some(native) = text else {
            return Ok(());
        };
        let (hash, list) = self.text_list(item, native)?;
        if let Some(list) = list {
            let list = &mut self.text_lists[list];
            match list.head {
                Some(_) => self.blocks[list.tail].next_text = Some(index),
                None => list.head = Some(index),
            }
            list.tail = index;
        } else {
            // Push before indexing: a quota failure on the push leaves no index entry
            // pointing past the end of `text_lists`.
            self.text_lists.push(TextList {
                key: index,
                head: Some(index),
                tail: index,
            })?;
            self.texts.insert(owner, hash, self.text_lists.len() - 1)?;
        }
        Ok(())
    }
    /// The hash of (item, kind) and the position of its list in `text_lists`, if it has one.
    fn text_list(&self, item: LocalId, native: &'static str) -> Result<(u64, Option<usize>)> {
        let hash = self.texts.hash((item.as_str(), native));
        let list = self.texts.find(hash, |list| {
            let b = &self.blocks[self.text_lists[list].key];
            Ok(b.item == item && b.text == Some(native))
        })?;
        Ok((hash, list))
    }
    pub(super) fn find_or_tool(&mut self, owner: &mut Writer, doc: &Document, x: usize) -> Result<usize> {
        if doc.member(x, "block_index")?.is_some() {
            return self.find(doc, x);
        }
        let index = self.blocks.len();
        self.blocks.push(Block {
            item: local(doc, doc.required(x, "item_id")?)?,
            canonical: u64::MAX - index as u64,
            index: 0,
            document: mapped(owner, |e| e.bytes(b"{\"type\":\"tool_use\"}"))?,
            strings: Pieces::new(owner)?,
            open: true,
            started: false,
            tool: None,
            explicit_block: false,
            start_origin: None,
            responses_text: false,
            text: None,
            next_text: None,
        })?;
        self.listed(owner, index)?;
        Ok(index)
    }
    pub(super) fn find_or_text(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        x: usize,
        native: &'static str,
    ) -> Result<usize> {
        if doc.member(x, "block_index")?.is_some() {
            return self.find(doc, x);
        }
        let item = local(doc, doc.required(x, "item_id")?)?;
        if let (_, Some(list)) = self.text_list(item, native)?
            && let Some(index) = self.text_lists[list].head
        {
            return Ok(index);
        }
        let index = self.blocks.len();
        let mut body = mapped(owner, |e| e.bytes(b"{}"))?;
        body.set(body.root(), "type", Value::Text(native))?;
        text_fields(&mut body, native)?;
        self.blocks.push(Block {
            item,
            canonical: u64::MAX - index as u64,
            index: 0,
            document: body,
            strings: Pieces::new(owner)?,
            open: true,
            started: false,
            tool: None,
            explicit_block: false,
            start_origin: None,
            responses_text: false,
            text: Some(native),
            next_text: None,
        })?;
        self.listed(owner, index)?;
        Ok(index)
    }
    pub(super) fn start_block(
        &mut self,
        owner: &mut Writer,
        index: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        self.begin(owner, output)?;
        if self.blocks[index].started {
            return Ok(());
        }
        // Client indexes count started blocks; a skipped empty text block takes none.
        self.order.push(index)?;
        let block = &mut self.blocks[index];
        block.index = self.order.len() as u64 - 1;
        let origin = block.start_origin.take();
        if self.mode == BodyMode::Streaming {
            output(native_event(owner, "content_block_start", origin.as_ref(), |e| {
                e.bytes(b",\"index\":")?;
                e.unsigned(block.index)?;
                e.bytes(b",\"content_block\":")?;
                let hidden: &[&str] = if block.responses_text {
                    &["partial_json", "web_citations"]
                } else {
                    &["partial_json"]
                };
                object(&block.document, block.document.root(), hidden, e)?;
                if let Some(doc) = &origin {
                    original_members(doc, doc.required(doc.root(), "x_ck")?, e)?;
                }
                Ok(())
            })?)?;
        }
        block.started = true;
        Ok(())
    }
    pub(super) fn close_block(
        &mut self,
        owner: &mut Writer,
        index: usize,
        origin: Option<&Document>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let block = &self.blocks[index];
        let empty =
            !block.started && (block.text == Some("text") || is(&block.document, block.document.root(), "type", "")?);
        if block.responses_text {
            self.finish_web_citations(owner, index, output)?;
        }
        if !empty {
            self.start_block(owner, index, output)?;
        }
        let block = &mut self.blocks[index];
        if !block.open {
            return Err(Error::Schema);
        }
        block.open = false;
        block.strings.complete(owner, &mut block.document)?;
        let (item, text) = (block.item, block.text);
        if self.mode == BodyMode::Streaming && !empty {
            output(native_event(owner, "content_block_stop", origin, |e| {
                e.bytes(b",\"index\":")?;
                e.unsigned(block.index)?;
                if let Some(doc) = origin {
                    original_members(doc, doc.required(doc.root(), "x_ck")?, e)?;
                }
                Ok(())
            })?)?;
        }
        if let Some(native) = text {
            let list = self.text_list(item, native)?.1.ok_or(Error::Schema)?;
            let list = &mut self.text_lists[list];
            while let Some(head) = list.head
                && !self.blocks[head].open
            {
                list.head = self.blocks[head].next_text;
            }
        }
        Ok(())
    }
    pub(super) fn fragment(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        value: usize,
        index: usize,
        (field, delta): (&'static str, &'static str),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        string(doc, value)?;
        let empty = doc.string_is(value, "")?;
        if !(empty && field == "text") {
            self.start_block(owner, index, output)?;
        }
        let block = &mut self.blocks[index];
        // An empty `signature_delta` would replace the signature in SDK accumulators.
        if self.mode == BodyMode::Streaming && !empty {
            output(native_event(owner, "content_block_delta", Some(doc), |e| {
                e.bytes(b",\"index\":")?;
                e.unsigned(block.index)?;
                e.bytes(b",\"delta\":{\"type\":")?;
                e.string(delta)?;
                e.bytes(b",")?;
                e.string(field)?;
                e.bytes(b":")?;
                doc.write(value, e)?;
                let x = doc.required(doc.root(), "x_ck")?;
                original_members_at(doc, x, "/delta", e)?;
                e.bytes(b"}")?;
                original_members(doc, x, e)
            })?)?;
        }
        // Tool JSON still needs validation at its end, where empty parts alone leave the block's empty
        // input; other streamed payloads need no second state copy.
        let tool = field == "partial_json";
        if (tool && !empty) || (!tool && (self.mode == BodyMode::Buffered || block.responses_text)) {
            let body = &mut block.document;
            let root = body.root();
            block.strings.append(owner, body, root, field, (doc, value))?;
        }
        Ok(())
    }
    pub(super) fn citation(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        value: usize,
        index: usize,
        source: Option<usize>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        self.start_block(owner, index, output)?;
        if self.mode == BodyMode::Streaming {
            let block = &self.blocks[index];
            output(native_event(owner, "content_block_delta", source.map(|_| doc), |e| {
                e.bytes(b",\"index\":")?;
                e.unsigned(block.index)?;
                e.bytes(b",\"delta\":{\"type\":\"citations_delta\",\"citation\":")?;
                doc.write(value, e)?;
                if let Some(x) = source {
                    original_members_at(doc, x, "/delta", e)?;
                }
                e.bytes(b"}")?;
                if let Some(x) = source {
                    original_members(doc, x, e)?;
                }
                Ok(())
            })?)?;
        } else {
            let incoming = mapped(owner, |e| doc.write(value, e))?;
            let body = &mut self.blocks[index].document;
            let value = body.absorb(incoming)?;
            let array = match body.member(body.root(), "citations")? {
                Some(n) => n,
                None => body.set(body.root(), "citations", Value::Array)?,
            };
            body.append(array, value)?;
        }
        Ok(())
    }
}
fn block_type(doc: &Document, anthropic: bool) -> Result<&'static str> {
    let root = doc.root();
    Ok(
        if is(doc, root, "kind", "text")? || (!anthropic && is(doc, root, "kind", "refusal")?) {
            "text"
        } else if is(doc, root, "kind", "thinking")?
            || is(doc, root, "kind", "reasoning")?
            || is(doc, root, "kind", "reasoning_summary")?
        {
            "thinking"
        } else if is(doc, root, "kind", "redacted")? {
            "redacted_thinking"
        } else if is(doc, root, "kind", "function")? {
            "tool_use"
        } else if is(doc, root, "kind", "server")? {
            "server_tool_use"
        } else if is(doc, root, "kind", "tool_result")? {
            "tool_result"
        } else if anthropic {
            "opaque"
        } else {
            ""
        },
    )
}

/// SDKs append deltas to these empty strings.
pub(super) fn text_fields(body: &mut Document, native: &'static str) -> Result<()> {
    let root = body.root();
    body.set(root, native, Value::Fragments)?;
    if native == "thinking" {
        body.set(root, "signature", Value::Fragments)?;
    }
    Ok(())
}
