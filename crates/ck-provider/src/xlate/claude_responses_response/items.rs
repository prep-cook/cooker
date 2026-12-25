//! Tool winners, usage and the output items shared by both response forms.

use super::*;

pub(super) struct Winner {
    pub(super) custom: bool,
    /// The client tool_search declaration.
    pub(super) tool_search: bool,
    apply_patch: bool,
    /// The declaration's local name and namespace (an apply_patch call's identity).
    pub(super) local_name: Vec<u8>,
    pub(super) namespace: Vec<u8>,
}

pub(super) struct Tools {
    pub(super) winners: HashMap<Vec<u8>, Winner>,
    pub(super) names: ToolNames,
    /// `upstream.claude.tool-search` as pinned for this response.
    pub(super) tool_search: bool,
}

impl Tools {
    pub(super) fn new(request: &[u8], tool_search: bool) -> Self {
        let root = gj::parse(request);
        let descriptors = tool_descriptors(&root, tool_search);
        let winners = tool_winners(&descriptors)
            .into_iter()
            .map(|(name, order)| {
                let d = &descriptors[order];
                let custom = d.kind == b"custom";
                let apply_patch = custom && crate::xlate::apply_patch::is_custom_tool(&d.tool);
                let local_name = if d.direct { d.name.clone() } else { d.child_name.clone() };
                let winner = Winner {
                    custom,
                    tool_search: d.client_search,
                    apply_patch,
                    local_name,
                    namespace: d.namespace.clone(),
                };
                (name, winner)
            })
            .collect();
        Tools {
            winners,
            names: ToolNames::build(&root, tool_search),
            tool_search,
        }
    }

    /// isToolSearch: a Claude tool name that maps to the client tool_search declaration.
    pub(super) fn is_tool_search(&self, name: &[u8]) -> bool {
        self.winner(name).is_some_and(|w| w.tool_search)
    }

    /// common.SetResponsesToolCallIdentity with the request's namespace split.
    pub(super) fn identity(&self, item: Vec<u8>, request: &[u8], qualified: &[u8], path: &str) -> Vec<u8> {
        with_identity(item, request, qualified, path, self.tool_search)
    }

    pub(super) fn winner(&self, claude_name: &[u8]) -> Option<&Winner> {
        self.winners.get(&self.names.identity(claude_name))
    }

    /// isApplyPatch: the original request's winning declaration decides.
    pub(super) fn is_apply_patch(&self, name: &[u8]) -> bool {
        self.winner(name).is_some_and(|w| w.apply_patch)
    }

    /// Two names for one block that resolve to different tools.
    pub(super) fn conflicting(&self, a: &[u8], b: &[u8]) -> bool {
        !a.is_empty() && !b.is_empty() && self.names.identity(a) != self.names.identity(b)
    }
}

/// validateApplyPatchSnapshots: equivalent JSON spellings are fine, a different complete
/// input is not.
pub(super) fn validate_patch_snapshots(previous: &[u8], current: &[u8]) -> Result<(), String> {
    let mut call = CallState::default();
    if !previous.is_empty() {
        call.finish_arguments(previous)?;
    }
    call.finish_arguments(current).map(|_| ())
}

/// finishClaudeApplyPatchArguments: complete streamed JSON is a complete snapshot that a
/// later snapshot may confirm but not extend.
pub(super) fn finish_patch_arguments(
    call: &mut CallState,
    arguments: &[u8],
    snapshot: &[u8],
) -> Result<(String, String), String> {
    if snapshot.is_empty() {
        return call.finish_arguments(arguments);
    }
    if gj::valid(arguments) {
        call.finish_arguments(arguments)?;
    }
    call.finish_arguments(snapshot)
}

/// A content block start's `input`, when it carries a snapshot (Claude's empty `{}`
/// placeholder does not).
pub(super) fn input_snapshot<'a>(cb: &Res<'a>) -> Option<Res<'a>> {
    let input = cb.get("input");
    (input.exists() && (!input.is_object() || !input.map().is_empty())).then_some(input)
}

pub(super) fn patch_failure() -> Error {
    Error(crate::xlate::apply_patch::UPSTREAM_ERROR_MESSAGE.into())
}

/// common.SetResponsesToolCallIdentity with the request's namespace split.
fn with_identity(mut item: Vec<u8>, request: &[u8], qualified: &[u8], path: &str, tool_search: bool) -> Vec<u8> {
    let (name, namespace) = split_qualified_call(request, qualified, tool_search);
    let at = |key: &str| {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path}.{key}")
        }
    };
    gj::set_str(&mut item, &at("name"), name);
    if namespace.is_empty() {
        gj::delete(&mut item, &at("namespace"));
    } else {
        gj::set_str(&mut item, &at("namespace"), namespace);
    }
    item
}

pub(super) fn reasoning_carrier(block: &Res<'_>) -> Vec<u8> {
    if block.get("type").str() == "redacted_thinking" {
        let data = block.get("data").bytes();
        if data.is_empty() {
            return vec![];
        }
        return [REDACTED_THINKING_PREFIX, &data].concat();
    }
    block.get("signature").bytes().into_owned()
}

#[derive(Default, Clone, Copy)]
pub(super) struct Usage {
    pub(super) input: i64,
    pub(super) output: i64,
    creation: i64,
    read: i64,
    pub(super) present: bool,
}

impl Usage {
    pub(super) fn merge(&mut self, usage: &Res<'_>) {
        if !usage.exists() {
            return;
        }
        self.present = true;
        for (key, slot) in [
            ("input_tokens", &mut self.input),
            ("output_tokens", &mut self.output),
            ("cache_creation_input_tokens", &mut self.creation),
            ("cache_read_input_tokens", &mut self.read),
        ] {
            let v = usage.get(key);
            if v.exists() {
                *slot = v.int();
            }
        }
    }

    /// (input, output, total, cached).
    pub(super) fn totals(&self) -> (i64, i64, i64, i64) {
        let input = self.input.wrapping_add(self.creation).wrapping_add(self.read);
        (input, self.output, input.wrapping_add(self.output), self.read)
    }
}

/// Go `claudeResponsesIncompleteDetails`: `pause_turn` (a server-tool
/// iteration pause) is unfinished too, but Responses has no matching reason,
/// so its details stay null.
pub(super) fn incomplete_details(stop: &[u8]) -> Option<&'static str> {
    let stop = trim_space(stop);
    if stop.eq_ignore_ascii_case(b"max_tokens") {
        Some(r#"{"reason":"max_output_tokens"}"#)
    } else if stop.eq_ignore_ascii_case(b"pause_turn") {
        Some("null")
    } else {
        None
    }
}

pub(super) fn output_status(stop: &[u8]) -> &'static str {
    if incomplete_details(stop).is_some() {
        "incomplete"
    } else {
        "completed"
    }
}

pub(super) fn web_search_query(input: &[u8]) -> Vec<u8> {
    if input.is_empty() {
        return vec![];
    }
    trim_space(&gj::get(input, "query").bytes()).to_vec()
}

pub(super) fn web_search_results(content: &Res<'_>) -> Option<Vec<u8>> {
    if content.is_object() {
        return Some(content.raw.to_vec());
    }
    if !content.is_array() {
        return None;
    }
    let mut results = vec![];
    content.each(|_, entry| {
        if entry.get("type").str() == "web_search_tool_result_error"
            || !trim_space(&entry.get("url").bytes()).is_empty()
        {
            results.push(entry.raw.to_vec());
        }
        true
    });
    Some(gj::join(&results))
}

pub(super) fn web_search_item(tool_use_id: &[u8], query: &[u8], results: Option<&Vec<u8>>) -> Vec<u8> {
    let mut item =
        br#"{"id":"","type":"web_search_call","status":"completed","action":{"type":"search","query":""}}"#.to_vec();
    gj::set_str(&mut item, "id", web_search_call_id(tool_use_id));
    gj::set_str(&mut item, "action.query", query);
    if let Some(results) = results.filter(|r| !r.is_empty()) {
        gj::set_raw(&mut item, "results", results);
    }
    item
}

/// json.Marshal of collected `citation.Value()` annotations.
pub(super) fn annotations_json(values: &[Vec<u8>]) -> Vec<u8> {
    gj::join(values)
}

/// unwrapCustomToolInput: the `input` string of the tool arguments, tolerating
/// truncated JSON.
pub(crate) fn unwrap_custom_tool_input(arguments: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(arguments);
    let v = gj::get(trimmed, "input");
    if v.exists() {
        return if v.kind == Kind::String {
            v.s.to_vec()
        } else {
            v.raw.to_vec()
        };
    }
    let Some(idx) = trimmed.windows(7).position(|w| w == b"\"input\"") else {
        return arguments.to_vec();
    };
    let rest = trim_space(&trimmed[idx + 7..]);
    let Some(rest) = rest.strip_prefix(b":") else {
        return arguments.to_vec();
    };
    let rest = trim_space(rest);
    let Some(content) = rest.strip_prefix(b"\"") else {
        return arguments.to_vec();
    };
    let hex4 = |s: &[u8]| -> Option<u32> {
        let h = s.get(..4)?;
        if !h.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()
    };
    let push_rune = |out: &mut Vec<u8>, r: u32| {
        let c = char::from_u32(r).unwrap_or('\u{FFFD}');
        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    };
    let mut out = vec![];
    let mut escape = false;
    let mut i = 0;
    while i < content.len() {
        let c = content[i];
        if escape {
            escape = false;
            match c {
                b'"' | b'\\' | b'/' => out.push(c),
                b'b' => out.push(8),
                b'f' => out.push(12),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'u' => {
                    if i + 4 < content.len()
                        && let Some(r) = hex4(&content[i + 1..])
                    {
                        if (0xD800..0xE000).contains(&r)
                            && i + 10 < content.len()
                            && &content[i + 5..i + 7] == b"\\u"
                            && let Some(r2) = hex4(&content[i + 7..])
                        {
                            let pair = if (0xD800..0xDC00).contains(&r) && (0xDC00..0xE000).contains(&r2) {
                                0x10000 + ((r - 0xD800) << 10) + (r2 - 0xDC00)
                            } else {
                                0xFFFD
                            };
                            push_rune(&mut out, pair);
                            i += 11;
                            continue;
                        }
                        push_rune(&mut out, r);
                        i += 5;
                        continue;
                    }
                    out.extend_from_slice(b"\\u");
                }
                _ => {
                    out.push(b'\\');
                    out.push(c);
                }
            }
        } else if c == b'\\' {
            escape = true;
        } else if c == b'"' {
            break;
        } else {
            out.push(c);
        }
        i += 1;
    }
    if escape {
        out.push(b'\\');
    }
    out
}

pub(super) struct WebSearch {
    pub(super) tool_use_id: Vec<u8>,
    pub(super) output_index: i64,
    pub(super) input: Vec<u8>,
    pub(super) results: Option<Vec<u8>>,
    pub(super) emitted: bool,
    pub(super) status: &'static str,
}

impl WebSearch {
    pub(super) fn render(&self) -> Vec<u8> {
        web_search_item(&self.tool_use_id, &web_search_query(&self.input), self.results.as_ref())
    }
}

pub(super) struct MessageItem {
    pub(super) id: Vec<u8>,
    pub(super) output_index: i64,
    pub(super) text: Vec<u8>,
    pub(super) annotations: Vec<Vec<u8>>,
    pub(super) status: &'static str,
}

/// toolSearchCallStatus: a completed call whose arguments are not a JSON object is
/// incomplete, so a truncated search is never presented as finished.
pub(super) fn tool_search_call_status(status: &'static str, arguments: &[u8]) -> &'static str {
    if status == "completed" && !is_json_object(arguments) {
        "incomplete"
    } else {
        status
    }
}

fn is_json_object(raw: &[u8]) -> bool {
    gj::valid(raw) && gj::parse(raw).is_object()
}

/// buildResponsesToolSearchCallItem: the tool_search_call item Codex parses.
pub(super) fn tool_search_call_item(call_id: &[u8], status: &str, arguments: &[u8]) -> Vec<u8> {
    let mut item =
        br#"{"id":"","type":"tool_search_call","status":"","call_id":"","execution":"client","arguments":{}}"#.to_vec();
    gj::set_str(&mut item, "id", [TOOL_SEARCH_ID_PREFIX, call_id].concat());
    gj::set_str(&mut item, "status", status);
    gj::set_str(&mut item, "call_id", call_id);
    if is_json_object(arguments) {
        gj::set_raw(&mut item, "arguments", arguments);
    }
    item
}

/// toolSearchCallEvent: Responses has no argument deltas for tool_search_call; Codex
/// dispatches the search from output_item.done.
pub(super) fn tool_search_call_event(name: &str, seq: i64, output_index: i64, item: &[u8]) -> Vec<u8> {
    let mut payload = br#"{"type":"","sequence_number":0,"output_index":0,"item":{}}"#.to_vec();
    gj::set_str(&mut payload, "type", name);
    gj::set_int(&mut payload, "sequence_number", seq);
    gj::set_int(&mut payload, "output_index", output_index);
    gj::set_raw(&mut payload, "item", item);
    event(name, &payload)
}
