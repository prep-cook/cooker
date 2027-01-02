//! Hosted search calls and citations from other protocols.
use super::*;
use ck_provider::codec::{
    gemini::grounding::{Grounding, Offsets},
    identity::answer_id,
    media::local_id,
};

pub(in crate::responses) fn start(doc: &Document, node: usize, x: usize) -> Result<bool> {
    Ok(is(doc, node, "kind", "server")?
        && is(doc, node, "name", "web_search")?
        && doc.member(node, "namespace")?.is_none()
        && is(doc, doc.required(x, "source")?, "protocol", "anthropic")?)
}

pub(in crate::responses) fn initialize(doc: &mut Document, item: usize) -> Result<()> {
    doc.set(item, "type", Value::Text("web_search_call"))?;
    let action = doc.set(item, "action", Value::Object)?;
    doc.set(action, "type", Value::Text("search"))?;
    Ok(())
}

pub(super) fn split(doc: &Document, item: usize) -> Result<bool> {
    Ok(doc.origin(item)?.is_some_and(|(_, carrier)| carrier == Some(CALL_ITEM))
        && is(doc, item, "type", "web_search_call")?)
}

pub(super) fn messages_citation(doc: &Document, x: usize) -> Result<bool> {
    // Buffered Messages citations have their own kind; streamed citations carry source metadata.
    if is(doc, doc.root(), "kind", "citations")? {
        return has_web_citation(doc, doc.required(doc.root(), "value")?);
    }
    Ok(is(doc, doc.root(), "kind", "citation")?
        && match doc.member(x, "source")? {
            Some(source) => is(doc, source, "protocol", "anthropic")?,
            None => false,
        })
}

pub(in crate::responses) fn result_failed(doc: &Document, result: usize) -> Result<bool> {
    let error = |node| is(doc, node, "type", "web_search_tool_result_error");
    if matches!(doc.node(result)?.value, Value::Object) {
        return error(result);
    }
    for entry in doc.children(result)? {
        if matches!(doc.node(entry)?.value, Value::Object) && error(entry)? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl<F: FnMut(&'static str, u64)> Egress<F> {
    pub(super) fn search_start(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &mut self.document;
        let id = ids::scoped_id(doc, at.x, "tool_call_id", self.id, "ws_")?;
        let (item, index) = item::call_item(doc, at, id, self.pending)?;
        initialize(doc, item)?;
        self.search_progress(owner, (item, index), output)
    }

    fn search_progress(
        &mut self,
        owner: &mut Writer,
        (item, index): (usize, u64),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        self.emit_item(owner, (item, index), "response.output_item.added", output)?;
        self.progress(owner, (item, index), "response.web_search_call.in_progress", output)?;
        self.progress(owner, (item, index), "response.web_search_call.searching", output)
    }

    pub(super) fn grounding(
        &mut self,
        owner: &mut Writer,
        incoming: &Document,
        x: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let Some(web) = Grounding::read(owner, incoming, x)? else {
            return self.unsupported(owner, output);
        };
        self.created(owner, output)?;
        self.strings.complete(owner, &mut self.document)?;
        self.grounded_text(owner, &web, output)?;
        let doc = &mut self.document;
        let list = doc.required(doc.root(), "output")?;
        let index = doc.children(list)?.count() as u64;
        let id = answer_id("ws_", self.id, local_id(b'w', index)?)?;
        let item = doc.add(None, Value::Object)?;
        doc.append(list, item)?;
        doc.set_id(item, "id", id)?;
        doc.set(item, "type", Value::Text("web_search_call"))?;
        doc.set(item, "status", Value::Text("in_progress"))?;
        let action = doc.absorb(web.action(owner)?)?;
        doc.rename(action, "action")?;
        doc.append(item, action)?;
        self.search_progress(owner, (item, index), output)?;
        self.search_end(owner, (item, index), false, output)
    }

    fn grounded_text(
        &mut self,
        owner: &mut Writer,
        web: &Grounding<'_>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if web.citations.is_empty() {
            return Ok(());
        }
        // Consecutive answer fragments share one output text part, even across SSE events.
        let doc = &self.document;
        let mut last = None;
        for (index, item) in doc.children(doc.required(doc.root(), "output")?)?.enumerate() {
            if let Some(content) = doc.member(item, "content")? {
                for (block, part) in doc.children(content)?.enumerate() {
                    if is(doc, part, "type", "output_text")?
                        && let Some(text) = doc.member(part, "text")?
                    {
                        last = Some(((item, index as u64), block as u64, part, text));
                    }
                }
            }
        }
        let Some((item, block, part, text)) = last else {
            return Ok(());
        };
        let mut offsets = Offsets::default();
        offsets.count(owner, doc, text)?;
        let list = doc.required(part, "annotations")?;
        let start = doc.children(list)?.count();
        for (i, citation) in web.citations.iter().enumerate() {
            let annotation = super::super::mapped(owner, |e| web.annotation(citation, &offsets, false, e))?;
            let value = self.document.absorb(annotation)?;
            self.document.append(list, value)?;
            self.publish_annotation(owner, item, (block, start + i, value), output)?;
        }
        Ok(())
    }

    pub(super) fn search_event(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        match kind {
            Kind::ToolEnd => self.search_action(at),
            Kind::ToolResult => {
                let result = self.document.required(at.node, "value")?;
                let failed = result_failed(&self.document, result)?;
                self.search_end(owner, (at.item, at.index), failed, output)
            }
            _ => Ok(()),
        }
    }

    /// The query is complete before the server reports whether the search succeeded.
    fn search_action(&mut self, at: At) -> Result<()> {
        let doc = &mut self.document;
        if let Some(query) = doc.remove(at.x, "web_search_query")? {
            let action = doc.required(at.item, "action")?;
            doc.rename(query, "query")?;
            doc.append(action, query)?;
        }
        Ok(())
    }

    /// The response can be incomplete, but a search call without a result has failed.
    pub(super) fn finish_searches(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &self.document;
        let mut next = doc.node(doc.required(doc.root(), "output")?)?.first;
        let mut index = 0;
        while let Some(item) = next {
            let doc = &self.document;
            next = doc.node(item)?.next;
            if split(doc, item)? && is(doc, item, "status", "in_progress")? {
                self.search_end(owner, (item, index), true, output)?;
            }
            index += 1;
        }
        Ok(())
    }

    fn search_end(
        &mut self,
        owner: &mut Writer,
        call: (usize, u64),
        failed: bool,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let status = if failed { "failed" } else { "completed" };
        self.document.set(call.0, "status", Value::Text(status))?;
        if !failed {
            self.progress(owner, call, "response.web_search_call.completed", output)?;
        }
        self.emit_item(owner, call, "response.output_item.done", output)
    }

    fn progress(
        &mut self,
        owner: &mut Writer,
        (item, index): (usize, u64),
        name: &str,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let payload = encode::scratch(owner, |e| item_fields(&self.document, item, index, e))?;
        self.emit(owner, name, |e| write_lease(&payload, e), output)
    }

    pub(super) fn annotation(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { node, x, item, .. } = at;
        let doc = &mut self.document;
        let (part, _, block) = find_part(doc, item, block_index(doc, x)?)?.ok_or(Error::Schema)?;
        let list = doc.member(part, "annotations")?;
        let value = doc.required(node, "value")?;
        let single = is(doc, node, "kind", "citation")?;
        if self.foreign && single && !is(doc, value, "type", "web_search_result_location")? {
            // Keep mixed citations in order once this block has a web citation to publish.
            match list {
                Some(list) if doc.origins(list)?.next().is_some() => {}
                _ => return Ok(()),
            }
        }
        let annotations = match list {
            Some(a) => a,
            None => doc.set(part, "annotations", Value::Array)?,
        };
        if is(doc, node, "kind", "citations")? && (doc.node(value)?.first.is_none() || has_web_citation(doc, value)?) {
            while let Some(citation) = doc.node(value)?.first {
                doc.detach(value, citation)?;
                if !web_citation(doc, annotations, citation)? {
                    // Publish mixed citations together in their original order.
                    doc.append(annotations, citation)?;
                    doc.bind_origin(citation, annotations, None)?;
                }
            }
            return Ok(());
        }
        if single && web_citation(doc, annotations, value)? {
            return Ok(());
        }
        doc.detach(node, value)?;
        doc.append(annotations, value)?;
        // A later annotation cannot overtake a citation waiting for the end of the block.
        if doc.origins(annotations)?.next().is_some() {
            return doc.bind_origin(value, annotations, None);
        }
        let position = doc.children(annotations)?.count() - 1;
        self.publish_annotation(owner, (at.item, at.index), (block, position, value), output)
    }

    /// A streamed citation can precede its text. The whole text block is the cited span.
    pub(super) fn finish_citations(
        &mut self,
        owner: &mut Writer,
        at: At,
        (part, block): (usize, u64),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &self.document;
        let Some(list) = doc.member(part, "annotations")? else {
            return Ok(());
        };
        let mut next = doc.node(list)?.first;
        let mut position = 0;
        if doc.origins(list)?.next().is_none() {
            return Ok(());
        }
        let mut chars = doc.chars(doc.required(part, "text")?)?;
        let mut length = 0;
        while chars.next_scalar()?.is_some() {
            length += 1;
        }
        while let Some(value) = next {
            let doc = &mut self.document;
            next = doc.node(value)?.next;
            if let Some((origin, carrier)) = doc.origin(value)?
                && origin == list
            {
                if carrier == Some("web_citation") {
                    doc.set(value, "end_index", Value::Unsigned(length))?;
                }
                self.publish_annotation(owner, (at.item, at.index), (block, position, value), output)?;
            }
            position += 1;
        }
        Ok(())
    }

    fn publish_annotation(
        &mut self,
        owner: &mut Writer,
        (item, index): (usize, u64),
        (block, position, value): (u64, usize, usize),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &self.document;
        let payload = encode::scratch(owner, |e| {
            item_fields(doc, item, index, e)?;
            e.bytes(b",\"content_index\":")?;
            e.unsigned(block)?;
            e.bytes(b",\"annotation_index\":")?;
            e.unsigned(position as u64)?;
            e.bytes(b",\"annotation\":")?;
            doc.write(value, e)
        })?;
        self.emit(
            owner,
            "response.output_text.annotation.added",
            |e| write_lease(&payload, e),
            output,
        )
    }
}

fn has_web_citation(doc: &Document, value: usize) -> Result<bool> {
    for citation in doc.children(value)? {
        if is(doc, citation, "type", "web_search_result_location")? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn web_citation(doc: &mut Document, list: usize, citation: usize) -> Result<bool> {
    if !is(doc, citation, "type", "web_search_result_location")? {
        return Ok(false);
    }
    let Some(url) = doc.remove(citation, "url")? else {
        return Ok(true);
    };
    let value = doc.add(None, Value::Object)?;
    doc.append(list, value)?;
    doc.bind_origin(value, list, Some("web_citation"))?;
    doc.set(value, "type", Value::Text("url_citation"))?;
    doc.append(value, url)?;
    if let Some(title) = doc.remove(citation, "title")?
        && !matches!(doc.node(title)?.value, Value::Null)
    {
        doc.append(value, title)?;
    } else {
        doc.set(value, "title", Value::Text(""))?;
    }
    doc.set(value, "start_index", Value::Unsigned(0))?;
    Ok(true)
}
