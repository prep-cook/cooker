use super::*;
use ck_provider::codec::anthropic::search::{location, result};
use ck_provider::codec::gemini::grounding::Grounding;

pub(super) struct ServerTool {
    id: LocalId,
    search: Option<WebSearch>,
}

struct WebSearch {
    start: Document,
    action: Option<Document>,
    results: Option<Document>,
}

impl Egress {
    pub(super) fn foreign_server_tool(&self, doc: &Document, x: usize, kind: Kind) -> Result<Option<usize>> {
        let Some(id) = doc.member(x, "tool_call_id")? else {
            return Ok(None);
        };
        let id = local(doc, id)?;
        if kind == Kind::ToolStart && is(doc, doc.root(), "kind", "server")? && !from(doc, x, "anthropic")? {
            return Ok(Some(self.server_tools.len()));
        }
        Ok(self.server_tools.iter().position(|tool| tool.id == id))
    }

    pub(super) fn server_tool_event(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        (at, kind, choice): (usize, Kind, Option<u64>),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if kind == Kind::ToolStart {
            let x = doc.required(doc.root(), "x_ck")?;
            let id = local(&doc, doc.required(x, "tool_call_id")?)?;
            let web = from(&doc, x, "responses")? && is(&doc, doc.root(), "name", "web_search")?;
            self.server_tools.push(ServerTool {
                id,
                search: web.then_some(WebSearch {
                    start: doc,
                    action: None,
                    results: None,
                }),
            })?;
            if !web {
                self.drop_event(kind, choice, "foreign hosted tool has no Anthropic carrier");
            }
        } else if kind == Kind::ToolEnd {
            let tool = self.server_tools.swap_remove(at);
            if let Some(search) = tool.search {
                self.web_search(owner, search, output)?;
            } else {
                self.drop_event(kind, choice, "foreign hosted tool has no Anthropic carrier");
            }
        } else if let Some(search) = &mut self.server_tools[at].search {
            match kind {
                Kind::Grounding => search.action = Some(doc),
                Kind::ToolResult => search.results = Some(doc),
                _ => {}
            }
        } else {
            self.drop_event(kind, choice, "foreign hosted tool has no Anthropic carrier");
        }
        Ok(())
    }

    fn web_search(
        &mut self,
        owner: &mut Writer,
        search: WebSearch,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if !search.is_search()? {
            return Ok(());
        }
        let doc = &search.start;
        let x = doc.required(doc.root(), "x_ck")?;
        let item = local(doc, doc.required(x, "item_id")?)?;
        let ids = doc.required(doc.required(x, "source")?, "ids")?;
        let id = text_member(doc, ids, "id")?;
        self.search_blocks(
            owner,
            item,
            id.map(|id| (doc, id)),
            search.query()?,
            search.sources()?,
            output,
        )
    }

    pub(super) fn grounding(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        x: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let Some(web) = Grounding::read(owner, doc, x)? else {
            return Ok(());
        };
        // The metadata usually arrives before the last text block closes. Its citations
        // belong to that block, but server tool blocks must not interrupt it.
        self.grounding = Some(web.action(owner)?);
        let Some(index) = self.blocks.iter().rposition(|b| b.text == Some("text") && b.started) else {
            return Ok(());
        };
        for citation in web.citations.iter() {
            let location = mapped(owner, |e| {
                location(
                    e,
                    |e| write_text(doc, citation.text, e),
                    |e| doc.write(citation.page.title, e),
                    |e| doc.write(citation.page.url, e),
                    Some(""),
                )
            })?;
            self.citation(owner, &location, location.root(), index, None, output)?;
        }
        Ok(())
    }

    pub(super) fn finish_grounding(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if let Some(action) = self.grounding.take() {
            let query = action.member(action.root(), "query")?.map(|q| (&action, q));
            let sources = action.required(action.root(), "sources")?;
            self.search_blocks(
                owner,
                LocalId::new("search")?,
                None,
                query,
                Some((&action, sources)),
                output,
            )?;
        }
        Ok(())
    }

    fn search_blocks(
        &mut self,
        owner: &mut Writer,
        item: LocalId,
        id: Option<(&Document, usize)>,
        query: Option<(&Document, usize)>,
        sources: Option<(&Document, usize)>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let stream = self.identity.stream_id;
        let write_id = |e: &mut Encoder<'_, '_>| {
            e.bytes(b"\"srvtoolu_")?;
            if let Some((doc, id)) = id {
                write_chars(doc, id, 0, u64::MAX, e)?;
            } else {
                e.bytes(stream.as_str().as_bytes())?;
                e.bytes(b"_")?;
                e.bytes(item.as_str().as_bytes())?;
            }
            e.bytes(b"\"")
        };
        let body = mapped(owner, |e| {
            e.bytes(b"{\"type\":\"server_tool_use\",\"id\":")?;
            write_id(e)?;
            e.bytes(b",\"name\":\"web_search\",\"input\":")?;
            write_query(query.filter(|_| self.mode == BodyMode::Buffered), e)?;
            e.bytes(b"}")
        })?;
        let index = self.search_block(owner, item, body)?;
        if self.mode == BodyMode::Streaming && query.is_some() {
            self.start_block(owner, index, output)?;
            output(event(owner, "content_block_delta", |e| {
                e.bytes(b",\"index\":")?;
                e.unsigned(self.blocks[index].index)?;
                e.bytes(b",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":")?;
                e.quoted_json(|e| write_query(query, e))?;
                e.bytes(b"}")
            })?)?;
        }
        self.close_block(owner, index, None, output)?;
        let body = mapped(owner, |e| {
            e.bytes(b"{\"type\":\"web_search_tool_result\",\"tool_use_id\":")?;
            write_id(e)?;
            e.bytes(b",\"content\":")?;
            write_results(sources, e)?;
            e.bytes(b"}")
        })?;
        let index = self.search_block(owner, item, body)?;
        self.close_block(owner, index, None, output)
    }

    fn search_block(&mut self, owner: &mut Writer, item: LocalId, document: Document) -> Result<usize> {
        let index = self.blocks.len();
        self.blocks.push(Block {
            item,
            canonical: 0,
            index: 0,
            document,
            strings: Pieces::new(owner)?,
            open: true,
            started: false,
            tool: None,
            explicit_block: false,
            start_origin: None,
            text: None,
            responses_text: false,
            next_text: None,
        })?;
        Ok(index)
    }

    pub(super) fn hold_web_citation(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        value: usize,
        index: usize,
    ) -> Result<()> {
        if text_member(doc, value, "url")?.is_none() || !is(doc, value, "type", "url_citation")? {
            return Ok(());
        }
        let citation = mapped(owner, |e| doc.write(value, e))?;
        let body = &mut self.blocks[index].document;
        let pending = match body.member(body.root(), "web_citations")? {
            Some(node) => node,
            None => body.set(body.root(), "web_citations", Value::Array)?,
        };
        let citation = body.absorb(citation)?;
        body.append(pending, citation)
    }

    pub(super) fn finish_web_citations(
        &mut self,
        owner: &mut Writer,
        index: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let block = &mut self.blocks[index];
        block.strings.complete(owner, &mut block.document)?;
        let body = &mut block.document;
        let citations = body.remove(body.root(), "web_citations")?;
        if let Some(citations) = citations.filter(|_| block.started) {
            let text = body.required(body.root(), "text")?;
            let translated = mapped(owner, |e| {
                e.bytes(b"[")?;
                for (i, citation) in body.children(citations)?.enumerate() {
                    if i != 0 {
                        e.bytes(b",")?;
                    }
                    location(
                        e,
                        |e| cited_text(body, text, citation, e),
                        |e| write_text(body, text_member(body, citation, "title")?, e),
                        |e| body.write(body.required(citation, "url")?, e),
                        // The source cannot issue a native continuation reference.
                        Some(""),
                    )?;
                }
                e.bytes(b"]")
            })?;
            for citation in translated.children(translated.root())? {
                self.citation(owner, &translated, citation, index, None, output)?;
            }
        }
        if self.mode == BodyMode::Streaming {
            // Text must stay available only until its last possible citation.
            self.blocks[index].document = Document::streaming(owner)?;
        }
        Ok(())
    }
}

impl WebSearch {
    fn action(&self) -> Result<Option<(&Document, usize)>> {
        let Some(action) = &self.action else { return Ok(None) };
        let value = action.required(action.root(), "value")?;
        Ok(matches!(action.node(value)?.value, Value::Object).then_some((action, value)))
    }

    fn is_search(&self) -> Result<bool> {
        let Some((action, value)) = self.action()? else {
            return Ok(true);
        };
        if action.member(value, "type")?.is_none() {
            return Ok(true);
        }
        Ok(matches!(text_member(action, value, "type")?, Some(kind) if action.string_is(kind, "search")?))
    }

    fn query(&self) -> Result<Option<(&Document, usize)>> {
        let Some((action, value)) = self.action()? else {
            return Ok(None);
        };
        Ok(text_member(action, value, "query")?.map(|n| (action, n)))
    }

    fn sources(&self) -> Result<Option<(&Document, usize)>> {
        if let Some(results) = &self.results {
            let value = results.required(results.root(), "value")?;
            let node = results.node(value)?;
            if matches!(node.value, Value::Array) && node.first.is_some() {
                return Ok(Some((results, value)));
            }
        }
        let Some((action, value)) = self.action()? else {
            return Ok(None);
        };
        Ok(action.member(value, "sources")?.map(|n| (action, n)))
    }
}

fn text_member(doc: &Document, node: usize, field: &str) -> Result<Option<usize>> {
    if !matches!(doc.node(node)?.value, Value::Object) {
        return Ok(None);
    }
    Ok(doc
        .member(node, field)?
        .filter(|&n| matches!(doc.node(n).map(|n| n.value), Ok(Value::String(_) | Value::Text(_)))))
}

fn write_text(doc: &Document, value: Option<usize>, e: &mut Encoder<'_, '_>) -> Result<()> {
    match value {
        Some(value) => doc.write(value, e),
        None => e.string(""),
    }
}

fn write_results(sources: Option<(&Document, usize)>, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"[")?;
    if let Some((doc, sources)) = sources {
        let mut first = true;
        for source in doc.children(sources)? {
            let Some(url) = text_member(doc, source, "url")? else {
                continue;
            };
            let Some((start, end)) = trimmed(doc, url)? else {
                continue;
            };
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            let url = |e: &mut Encoder<'_, '_>| quoted_range(doc, url, start, end, e);
            let title = match text_member(doc, source, "title")? {
                Some(n) => trimmed(doc, n)?.map(|(start, end)| (n, start, end)),
                None => None,
            };
            result(
                e,
                Some(|e: &mut Encoder<'_, '_>| match title {
                    Some((n, start, end)) => quoted_range(doc, n, start, end, e),
                    None => url(e),
                }),
                url,
                Some(""),
            )?;
        }
    }
    e.bytes(b"]")
}

fn trimmed(doc: &Document, text: usize) -> Result<Option<(u64, u64)>> {
    let mut start = None;
    let mut end = 0;
    let mut index = 0;
    let mut chars = doc.chars(text)?;
    while let Some(c) = chars.next_scalar()? {
        if !c.is_whitespace() {
            start.get_or_insert(index);
            end = index + 1;
        }
        index += 1;
    }
    Ok(start.map(|start| (start, end)))
}

fn write_query(query: Option<(&Document, usize)>, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    if let Some((doc, query)) = query {
        e.bytes(b"\"query\":")?;
        doc.write(query, e)?;
    }
    e.bytes(b"}")
}

fn cited_text(doc: &Document, text: usize, citation: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let index = |name| {
        doc.member(citation, name)
            .ok()
            .flatten()
            .and_then(|n| doc.unsigned(n).ok())
    };
    e.bytes(b"\"")?;
    if let (Some(start), Some(end)) = (index("start_index"), index("end_index")) {
        write_chars(doc, text, start, end, e)?;
    }
    e.bytes(b"\"")
}

fn write_chars(doc: &Document, text: usize, start: u64, end: u64, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut chars = doc.chars(text)?;
    for at in 0..end {
        let Some(c) = chars.next_scalar()? else { break };
        if at >= start {
            e.escaped(c.encode_utf8(&mut [0; 4]))?;
        }
    }
    Ok(())
}

fn quoted_range(doc: &Document, text: usize, start: u64, end: u64, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"\"")?;
    write_chars(doc, text, start, end, e)?;
    e.bytes(b"\"")
}
