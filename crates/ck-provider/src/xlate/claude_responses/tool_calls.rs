//! Tool-call history, web search and tool search.

use super::*;

pub(super) fn history_tool_identities(root: &Res<'_>) -> Vec<Vec<u8>> {
    let mut ids = vec![];
    let input = root.get("input");
    if input.is_array() {
        input.each(|_, item| {
            if matches!(&*item.get("type").bytes(), b"function_call" | b"custom_tool_call") {
                let mut name = item.get("name").bytes().into_owned();
                let namespace = trim_space(&item.get("namespace").bytes()).to_vec();
                if !namespace.is_empty() {
                    name = qualify_namespace_name(&namespace, &name);
                }
                if !name.is_empty() {
                    ids.push(name);
                }
            }
            true
        });
    }
    ids
}

/// splitResponsesQualifiedFunctionCallFromRequest: a Claude tool name back to the
/// client's `(name, namespace)`.
pub(crate) fn split_qualified_call(request: &[u8], qualified: &[u8], tool_search: bool) -> (Vec<u8>, Vec<u8>) {
    let qualified = trim_space(qualified);
    if qualified.is_empty() {
        return (vec![], vec![]);
    }
    let root = gj::parse(request);
    let descriptors = tool_descriptors(&root, tool_search);
    let winners = tool_winners(&descriptors);
    let identity = ToolNames::with_descriptors(&root, &descriptors, &winners).identity(qualified);
    match winners.get(&identity).map(|&o| &descriptors[o]) {
        Some(d) if !d.direct => (d.child_name.clone(), d.namespace.clone()),
        _ => (identity, vec![]),
    }
}

// ---------------------------------------------------------------------------------------
// Web search (*_web_search.go)

pub(crate) fn web_search_call_id(claude_tool_use_id: &[u8]) -> Vec<u8> {
    [WEB_SEARCH_ID_PREFIX, claude_tool_use_id].concat()
}

fn web_search_tool_use_id(item_id: &[u8]) -> Vec<u8> {
    let body = trim_space(item_id);
    let body = body.strip_prefix(WEB_SEARCH_ID_PREFIX).unwrap_or(body);
    let body = body.strip_prefix(SERVER_TOOL_ID_PREFIX).unwrap_or(body);
    let mut sanitized = vec![];
    let mut i = 0;
    while i < body.len() {
        let (c, n) = gj::decode_rune(&body[i..]);
        match c {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => sanitized.push(c as u8),
            _ => sanitized.push(b'_'),
        }
        i += n;
    }
    if sanitized.is_empty() {
        return vec![];
    }
    [SERVER_TOOL_ID_PREFIX, &sanitized].concat()
}

pub(super) fn web_search_call_to_claude(item: &Res<'_>) -> Vec<Vec<u8>> {
    let id = web_search_tool_use_id(&item.get("id").bytes());
    if id.is_empty() {
        return vec![];
    }
    let mut tool_use = br#"{"type":"server_tool_use","id":"","name":"","input":{}}"#.to_vec();
    gj::set_str(&mut tool_use, "id", &id);
    gj::set_str(&mut tool_use, "name", "web_search");
    let query = ["action.query", "action.queries.0", "action.url"]
        .iter()
        .map(|p| trim_space(&item.get(p).bytes()).to_vec())
        .find(|q| !q.is_empty())
        .unwrap_or_default();
    if !query.is_empty() {
        gj::set_str(&mut tool_use, "input.query", query);
    }
    let mut result = br#"{"type":"web_search_tool_result","tool_use_id":"","content":[]}"#.to_vec();
    gj::set_str(&mut result, "tool_use_id", &id);
    let results = item.get("results");
    let content = if results.is_object() {
        Some(results.raw.to_vec())
    } else if results.is_array() {
        let mut blocks = vec![];
        results.each(|_, entry| {
            if entry.get("type").str() == "web_search_tool_result_error" {
                blocks.push(entry.raw.to_vec());
            } else if !trim_space(&entry.get("encrypted_content").bytes()).is_empty() {
                let mut block = entry.raw.to_vec();
                gj::set_str(&mut block, "type", "web_search_result");
                blocks.push(block);
            }
            true
        });
        (!blocks.is_empty()).then(|| gj::join(&blocks))
    } else {
        None
    };
    if let Some(content) = content {
        gj::set_raw(&mut result, "content", content);
    }
    vec![tool_use, result]
}

pub(super) fn attach_citations(block: Vec<u8>, annotations: &Res<'_>) -> Vec<u8> {
    if !annotations.is_array() {
        return block;
    }
    let mut citations = vec![];
    annotations.each(|_, a| {
        if !trim_space(&a.get("encrypted_index").bytes()).is_empty() {
            citations.push(a.raw.to_vec());
        }
        true
    });
    if citations.is_empty() {
        return block;
    }
    let mut out = block.clone();
    if gj::set_raw(&mut out, "citations", gj::join(&citations)) {
        out
    } else {
        block
    }
}

// ---------------------------------------------------------------------------------------
// Tool search (claude_openai-responses_tool_search.go)
//
// Codex declares client-executed tool search as {"type":"tool_search","execution":
// "client"} and keeps deferred tools out of tools[]. The model calls it through a
// tool_search_call item, Codex runs the search and replays a tool_search_output item
// whose tools[] become callable from then on. Claude has no counterpart, so the
// declaration becomes an ordinary tool, the call and output a tool_use/tool_result pair,
// and every tool discovered in history is declared on later requests.
//
// With native tool search, discovered tools are declared with defer_loading and
// referenced through tool_reference blocks. Anthropic keeps the prompt cache when
// deferred tools are added, but not when a request goes from no deferred tool to one,
// so a constant deferred anchor is declared from the first request on and discoveries
// only append after it (97ba1e89).

/// Both the declaration type and the tool name, as Codex names the tool after its type.
pub(crate) const TOOL_SEARCH: &[u8] = b"tool_search";
/// Codex's item id prefix for tool_search_call.
pub(crate) const TOOL_SEARCH_ID_PREFIX: &[u8] = b"tsc_";
/// The constant deferred tool declared with native tool search; nothing references it.
pub(super) const DEFERRED_ANCHOR_NAME: &str = "tool_search_deferred_anchor";
pub(super) const DEFERRED_ANCHOR: &[u8] = br#"{"name":"tool_search_deferred_anchor","description":"Placeholder that is never loaded; tool search returns the real tools.","input_schema":{"type":"object","properties":{}},"defer_loading":true}"#;
const TOOL_SEARCH_SCHEMA: &[u8] = br#"{"type":"object","properties":{"query":{"type":"string","description":"Search query for deferred tools."},"limit":{"type":"number","description":"Maximum number of tools to return."}},"required":["query"],"additionalProperties":false}"#;

/// isResponsesClientToolSearch: hosted (server) search cannot run on Claude.
pub(super) fn is_client_tool_search(tool: &Res<'_>) -> bool {
    trim_space(&tool.get("type").bytes()) == TOOL_SEARCH && trim_space(&tool.get("execution").bytes()) == b"client"
}

/// convertResponsesToolSearchToolToClaude: the client's declared schema, with the
/// required string `query` Codex parses.
pub(super) fn tool_search_tool_to_claude(tool: &Res<'_>, claude_name: &[u8]) -> Vec<u8> {
    let parameters = tool.get("parameters");
    let mut schema = if parameters.is_object() {
        common::normalize_claude_tool_input_schema(Some(&parameters.raw))
    } else {
        TOOL_SEARCH_SCHEMA.to_vec()
    };
    if gj::get(&schema, "properties.query.type").str() != "string" {
        gj::set_raw(
            &mut schema,
            "properties.query",
            br#"{"type":"string","description":"Search query for deferred tools."}"#,
        );
    }
    let required = gj::get(&schema, "required");
    if !(required.is_array()
        && required
            .array()
            .iter()
            .any(|r| r.kind == Kind::String && &*r.s == b"query"))
    {
        gj::set_str(&mut schema, "required.-1", "query");
    }
    let mut t = br#"{"name":"","description":"","input_schema":{}}"#.to_vec();
    gj::set_str(&mut t, "name", claude_name);
    gj::set_str(&mut t, "description", tool_description(tool));
    gj::set_raw(&mut t, "input_schema", schema);
    t
}

/// convertResponsesToolSearchCallToClaude: a client tool_search_call as an assistant
/// tool_use, with its raw call id. Hosted calls have no call id.
pub(super) fn tool_search_call_to_claude(item: &Res<'_>, claude_name: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let call_id = trim_space(&item.get("call_id").bytes()).to_vec();
    if call_id.is_empty() || trim_space(&item.get("execution").bytes()) != b"client" {
        return None;
    }
    let mut tool_use = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
    gj::set_str(&mut tool_use, "id", common::sanitize_claude_tool_id(&call_id));
    gj::set_str(&mut tool_use, "name", claude_name);
    let arguments = item.get("arguments");
    let decoded;
    let arguments = if arguments.kind == Kind::String {
        decoded = arguments.s.to_vec();
        gj::parse(&decoded)
    } else {
        arguments
    };
    if arguments.is_object() {
        gj::set_raw(&mut tool_use, "input", &arguments.raw);
    }
    Some((tool_use, call_id))
}

/// The descriptors of the tools a tool_search_output loaded.
fn discovered<'a>(item: &Res<'a>) -> Vec<Descriptor<'a>> {
    let tools = item.get("tools");
    let mut out = vec![];
    append_descriptors(&mut out, &tools, DISCOVERED, true);
    out
}

/// responsesToolSearchOutputText: discovered tools for the model, by name; their
/// definitions are declared in tools[].
pub(super) fn tool_search_output_text(item: &Res<'_>, names: &ToolNames) -> Vec<u8> {
    let found: Vec<Vec<u8>> = discovered(item).iter().map(|d| names.claude_name(&d.name)).collect();
    if found.is_empty() {
        return b"No matching tools were found.".to_vec();
    }
    [&b"Tools now available to call: "[..], &found.join(&b", "[..]), b"."].concat()
}

/// responsesToolSearchOutputContent: the raw tool_result content of a paired
/// tool_search_output. With native tool search, a tool_reference for each tool that
/// loads only through search, so Claude expands its deferred definition here; tools
/// declared directly need none, and without any the text summary is used.
pub(super) fn tool_search_output_content(
    item: &Res<'_>,
    names: &ToolNames,
    descriptors: &[Descriptor<'_>],
    winners: &HashMap<Vec<u8>, usize>,
    native: bool,
) -> Vec<u8> {
    if native {
        let mut references = vec![];
        let mut seen = HashSet::new();
        for d in discovered(item) {
            let Some(winner) = winners.get(&d.name).map(|&w| &descriptors[w]) else {
                continue;
            };
            if winner.priority != DISCOVERED || !matches!(winner.kind.as_slice(), b"function" | b"custom") {
                continue;
            }
            let claude_name = names.claude_name(&d.name);
            if !seen.insert(claude_name.clone()) {
                continue;
            }
            let mut reference = br#"{"type":"tool_reference","tool_name":""}"#.to_vec();
            gj::set_str(&mut reference, "tool_name", claude_name);
            references.push(reference);
        }
        if !references.is_empty() {
            return gj::join(&references);
        }
    }
    let mut text = br#"{"text":""}"#.to_vec();
    gj::set_str(&mut text, "text", tool_search_output_text(item, names));
    gj::get(&text, "text").raw.to_vec()
}
