//! Codex web search calls as Claude server tool blocks.

use super::*;

impl State {
    /// codexWebSearchToolUseID.
    fn web_search_id(&mut self, root: &Res<'_>, item: &Res<'_>) -> Vec<u8> {
        for path in ["id", "output_item_id", "call_id"] {
            for source in [item, root] {
                let value = trim_space(&source.get(path).bytes()).to_vec();
                if !value.is_empty() {
                    return value;
                }
            }
        }
        if !self.last_web_search_id.is_empty() {
            return self.last_web_search_id.clone();
        }
        for source in [item, root] {
            let value = trim_space(&source.get("item_id").bytes()).to_vec();
            if !value.is_empty() {
                return value;
            }
        }
        let id = format!("web_search_{}", self.block_index).into_bytes();
        self.last_web_search_id = id.clone();
        id
    }

    /// appendCodexWebSearchServerToolUse.
    fn web_search_use(&mut self, root: &Res<'_>, item: &Res<'_>, out: &mut Vec<u8>) {
        let id = self.web_search_id(root, item);
        if id.is_empty() {
            return;
        }
        let query = web_search_query(root, item);
        let started = self.web_search_uses.contains(&id);
        if started && query.is_empty() {
            return;
        }
        if !started {
            self.stop_text(out);
            self.finalize_thinking(out);
            let mut start = indexed(
                br#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"","name":"web_search","input":{}}}"#,
                self.block_index,
            );
            gj::set_str(&mut start, "content_block.id", &id);
            event(out, "content_block_start", &start);
        }
        if !query.is_empty() {
            Self::argument_delta(out, &query_json(&query), self.block_index);
        }
        if !started {
            event(
                out,
                "content_block_stop",
                &indexed(br#"{"type":"content_block_stop","index":0}"#, self.block_index),
            );
            self.web_search_uses.insert(id);
            self.block_index += 1;
        }
    }

    /// appendCodexWebSearchToolResult.
    pub(super) fn web_search_result(&mut self, root: &Res<'_>, item: &Res<'_>, out: &mut Vec<u8>) {
        let id = self.web_search_id(root, item);
        if id.is_empty() {
            return;
        }
        self.web_search_use(root, item, out);
        if self.web_search_results.contains(&id) {
            return;
        }
        let content = web_search_results(root, item);
        if web_search_query(root, item).is_empty() && content.is_none() && !item.get("action").exists() {
            return;
        }
        let mut start = indexed(
            br#"{"type":"content_block_start","index":0,"content_block":{"type":"web_search_tool_result","tool_use_id":"","content":[]}}"#,
            self.block_index,
        );
        gj::set_str(&mut start, "content_block.tool_use_id", &id);
        if let Some(content) = content {
            gj::set_raw(&mut start, "content_block.content", content);
        }
        event(out, "content_block_start", &start);
        event(
            out,
            "content_block_stop",
            &indexed(br#"{"type":"content_block_stop","index":0}"#, self.block_index),
        );
        self.block_index += 1;
        if id == self.last_web_search_id {
            self.last_web_search_id.clear();
        }
        self.web_search_results.insert(id);
    }
}

/// codexWebSearchQuery.
fn web_search_query(root: &Res<'_>, item: &Res<'_>) -> Vec<u8> {
    for path in ["action.query", "query", "input.query"] {
        for source in [item, root] {
            let value = trim_space(&source.get(path).bytes()).to_vec();
            if !value.is_empty() {
                return value;
            }
        }
    }
    vec![]
}

/// `json.Marshal(map[string]string{"query": query})`.
fn query_json(query: &[u8]) -> Vec<u8> {
    [&br#"{"query":"#[..], &gj::quote(query), b"}"].concat()
}

/// codexWebSearchResultContent: `web_search_result` blocks (`None`: no results array).
pub(super) fn web_search_results(root: &Res<'_>, item: &Res<'_>) -> Option<Vec<u8>> {
    let results = [
        item.get("results"),
        root.get("results"),
        item.get("action.sources"),
        root.get("action.sources"),
    ]
    .into_iter()
    .find(Res::is_array)?;
    let mut blocks = vec![];
    results.each(|_, result| {
        let url = trim_space(&result.get("url").bytes()).to_vec();
        if url.is_empty() {
            return true;
        }
        let mut block = br#"{"type":"web_search_result","title":"","url":"","page_age":null}"#.to_vec();
        gj::set_str(&mut block, "url", &url);
        let mut title = trim_space(&result.get("title").bytes()).to_vec();
        if title.is_empty() {
            title = url;
        }
        gj::set_str(&mut block, "title", &title);
        blocks.push(block);
        true
    });
    Some(if blocks.is_empty() {
        b"[]".to_vec()
    } else {
        gj::join(&blocks)
    })
}

/// appendCodexWebSearchNonStreamBlocks: a server_tool_use and its web_search_tool_result.
pub(super) fn web_search_blocks(blocks: &mut Vec<Vec<u8>>, item: &Res<'_>, seen: &mut HashSet<Vec<u8>>) {
    let id = trim_space(&item.get("id").bytes()).to_vec();
    if id.is_empty() || seen.contains(&id) {
        return;
    }
    let empty = Res::default();
    let query = web_search_query(&empty, item);
    let results = web_search_results(&empty, item);
    if query.is_empty() && results.is_none() {
        return;
    }
    let mut use_block = br#"{"type":"server_tool_use","id":"","name":"web_search","input":{}}"#.to_vec();
    gj::set_str(&mut use_block, "id", &id);
    if !query.is_empty() {
        gj::set_raw(&mut use_block, "input", query_json(&query));
    }
    blocks.push(use_block);
    let mut result_block = br#"{"type":"web_search_tool_result","tool_use_id":"","content":[]}"#.to_vec();
    gj::set_str(&mut result_block, "tool_use_id", &id);
    if let Some(results) = results {
        gj::set_raw(&mut result_block, "content", results);
    }
    blocks.push(result_block);
    seen.insert(id);
}
