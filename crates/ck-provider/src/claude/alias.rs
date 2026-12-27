//! MCP tool aliasing for the Claude Code wire (helps/claude_mcp_alias.go and the
//! remap/restore half of claude_executor_request.go).
//!
//! Custom tool names become stable `mcp__<word>_<word>__<word>_<name>` aliases keyed
//! by the downstream caller's key, consistently in declarations, tool_choice and
//! history. Responses are restored with the request-local inverse map, in buffered
//! JSON and per SSE event. Server tools and names already shaped like MCP tools are
//! never renamed.

use ck_config::gostr::GoStr;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::json as gj;
use sha2::{Digest, Sha256};

use crate::rawjson;

mod restore;
#[cfg(test)]
pub(super) use restore::alias_parts;
#[cfg(test)]
use restore::{Resolver, alias_server};
pub(crate) use restore::{restore_event_payload, restore_response};

fn words() -> &'static [&'static str] {
    static WORDS: OnceLock<Vec<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| include_str!("bip39_words.txt").split_whitespace().collect())
}

pub(crate) const DEFAULT_SECRET: &str = "cpa-claude-mcp-default-caller";

pub(crate) fn is_mcp_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 || !name.starts_with("mcp__") {
        return false;
    }
    let rest = &name[5..];
    let Some(sep) = rest.find("__") else { return false };
    if sep == 0 || sep + 2 >= rest.len() {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn is_server_tool_type(kind: &str) -> bool {
    let kind = kind.trim().go_lower();
    [
        "advisor_",
        "agent_toolset_",
        "bash_",
        "code_execution_",
        "computer_",
        "memory_",
        "text_editor_",
        "tool_search_tool_",
        "web_fetch_",
        "web_search_",
    ]
    .iter()
    .any(|p| kind.starts_with(p))
}

/// HMAC-SHA256(secret, "cpa-claude-mcp-alias-v2\0" + purpose + "\0" + original).
pub(super) fn digest(secret: &str, purpose: &str, original: &str) -> [u8; 32] {
    let mut key = [0u8; 64];
    if secret.len() > 64 {
        key[..32].copy_from_slice(&Sha256::digest(secret.as_bytes()));
    } else {
        key[..secret.len()].copy_from_slice(secret.as_bytes());
    }
    let pad = |byte: u8| key.map(|k| k ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(b"cpa-claude-mcp-alias-v2\0")
        .chain_update(purpose.as_bytes())
        .chain_update([0])
        .chain_update(original.as_bytes())
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn word(digest: &[u8], offset: usize) -> &'static str {
    let base = usize::from(u16::from_be_bytes([digest[offset], digest[offset + 1]]));
    words()[base % words().len()]
}

fn server(secret: &str) -> String {
    let d = digest(secret, "server", "");
    format!("{}_{}", word(&d, 0), word(&d, 2))
}

fn semantic_suffix(original: &str, max: usize) -> String {
    let mut out = String::new();
    let mut pending = false;
    for c in original.chars() {
        if !(c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            pending = !out.is_empty();
            continue;
        }
        if pending && out.len() + 1 < max {
            out.push('_');
        }
        pending = false;
        if out.len() >= max {
            break;
        }
        out.push(c);
    }
    let trimmed = out.trim_matches(['_', '-']);
    if trimmed.is_empty() {
        "tool".into()
    } else {
        trimmed.into()
    }
}

/// The name's part of its candidate aliases, one per word length from 3 to 8 letters: a
/// longer word leaves it less of the 64 bytes.
type Suffixes = [String; 6];

fn suffixes(server: &str, original: &str) -> Suffixes {
    let around_word = "mcp__".len() + server.len() + "__".len() + "_".len();
    std::array::from_fn(|i| semantic_suffix(original, 64usize.saturating_sub(around_word + i + 3).max(1)))
}

/// `AllocateClaudeMCPToolAlias`: the first free word from the tool digest onward.
///
/// `full` holds the suffixes that found no free word. Names with equal suffixes have the
/// same candidates and `reserved` only grows, so they are not probed again.
fn allocate(secret: &str, original: &str, reserved: &HashSet<String>, full: &mut HashSet<Suffixes>) -> Option<String> {
    let server = server(secret);
    let suffixes = suffixes(&server, original);
    if full.contains(&suffixes) {
        return None;
    }
    let d = digest(secret, "tool", original);
    let base = usize::from(u16::from_be_bytes([d[0], d[1]])) % words().len();
    let free = (0..words().len())
        .map(|attempt| {
            let word = words()[(base + attempt) % words().len()];
            format!("mcp__{server}__{word}_{}", suffixes[word.len() - 3])
        })
        .find(|alias| !reserved.contains(alias));
    if free.is_none() {
        full.insert(suffixes);
    }
    free
}

/// Inverse map: alias → original (passthrough MCP names map to themselves).
pub(crate) type Reverse = HashMap<String, String>;

/// One rename: the JSON path and either a raw replacement (the rebuilt `tools` array) or
/// an alias string.
enum Edit {
    Raw(String, String),
    Alias(String, String),
}

/// `remapOAuthToolNamesWithOptions`: every declared client tool gets an MCP alias in
/// declarations, `tool_choice` and history. Valid bodies are edited in one copy at the
/// values' offsets (`remapOAuthToolNamesWithBatchedEdits`); a body whose offsets are not
/// usable, such as malformed JSON, gets the same renames by path through sjson
/// (`remapOAuthToolNamesWithOptionsLegacy`), as Go does.
pub(crate) fn remap(body: &str, secret: &str) -> (String, Reverse) {
    let (edits, reverse) = plan(body.as_bytes(), secret);
    if gj::valid(body.as_bytes())
        && let Some(out) = apply_at_offsets(body, &edits)
    {
        return (out, reverse);
    }
    let mut out = body.as_bytes().to_vec();
    for (edit, _) in &edits {
        let updated = match edit {
            Edit::Raw(path, raw) => gj::try_set_raw(&out, path.as_str(), raw),
            Edit::Alias(path, alias) => gj::try_set_str(&out, path.as_str(), alias),
        };
        if let Ok(updated) = updated {
            out = updated;
        }
    }
    let out = String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    (out, reverse)
}

/// Byte range of a value in the body.
type Span = Option<(usize, usize)>;

/// Byte range of `value` in `body`, when it borrows `body` at the index gjson gave it.
fn span(body: &[u8], value: &gj::Res<'_>) -> Span {
    let raw = value.raw();
    let start = (raw.as_ptr() as usize).checked_sub(body.as_ptr() as usize)?;
    (start == value.index && !raw.is_empty() && start + raw.len() <= body.len()).then_some((start, start + raw.len()))
}

/// The renames of [`remap`] and the inverse map, read with Go's gjson semantics (which
/// also read malformed JSON the way Go does). Each rename carries where this walk found
/// its value, so applying the renames does not look every path up again from the start.
fn plan(body: &[u8], secret: &str) -> (Vec<(Edit, Span)>, Reverse) {
    let mut reverse = Reverse::new();
    let record = |reverse: &mut Reverse, original: &str, renamed: &str| {
        reverse.entry(renamed.to_owned()).or_insert_with(|| original.to_owned());
    };
    let tools = gj::get(body, "tools");
    let tool_list = if tools.exists() && tools.is_array() {
        tools.array()
    } else {
        Vec::new()
    };
    let name_of = |tool: &gj::Res<'_>| tool.get("name").str().into_owned();
    let type_of = |tool: &gj::Res<'_>| tool.get("type").str().into_owned();
    // AugmentClaudeBuiltinToolRegistry, then every declared name.
    let mut reserved: HashSet<String> = ["web_search", "code_execution", "text_editor", "computer"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut protected = HashSet::new();
    for tool in &tool_list {
        let name = name_of(tool);
        if !name.is_empty() {
            reserved.insert(name.clone());
        }
        if is_server_tool_type(&type_of(tool)) {
            protected.insert(name);
        }
    }
    let mut forward: HashMap<String, String> = HashMap::new();
    let mut passthrough = Vec::new();
    let mut full = HashSet::new();
    for tool in &tool_list {
        let name = name_of(tool);
        if is_server_tool_type(&type_of(tool)) || name.is_empty() {
            continue;
        }
        if is_mcp_name(&name) {
            passthrough.push(name);
            continue;
        }
        if forward.contains_key(&name) {
            continue;
        }
        if let Some(alias) = allocate(secret, &name, &reserved, &mut full) {
            reserved.insert(alias.clone());
            forward.insert(name, alias);
        }
    }
    // recordPassthroughMCPTools: only when something was aliased.
    if !forward.is_empty() {
        for name in &passthrough {
            record(&mut reverse, name, name);
        }
    }
    let rewrite = |name: &str| -> Option<String> {
        if name.is_empty() || protected.contains(name) || is_mcp_name(name) {
            return None;
        }
        forward.get(name).filter(|a| a.as_str() != name).cloned()
    };
    let mut edits = Vec::new();
    // 1. tools[]: typed declarations lose `type`, client names become aliases.
    let needs_tools_rewrite = tool_list.iter().any(|t| {
        let kind = type_of(t);
        !is_server_tool_type(&kind) && (!kind.trim().is_empty() || rewrite(&name_of(t)).is_some())
    });
    if needs_tools_rewrite {
        let mut rebuilt = Vec::new();
        for tool in &tool_list {
            let raw = String::from_utf8_lossy(tool.raw()).into_owned();
            if is_server_tool_type(&type_of(tool)) {
                rebuilt.push(raw);
                continue;
            }
            let mut raw = raw;
            if !type_of(tool).trim().is_empty() {
                raw = rawjson::delete(&raw, "type");
            }
            let name = name_of(tool);
            if let Some(alias) = rewrite(&name) {
                raw = rawjson::set_str(&raw, "name", &alias);
                record(&mut reverse, &name, &alias);
            }
            rebuilt.push(raw);
        }
        edits.push((
            Edit::Raw("tools".into(), format!("[{}]", rebuilt.join(","))),
            span(body, &tools),
        ));
    }
    // 2. tool_choice naming a declared client tool.
    if gj::get(body, "tool_choice.type").str() == "tool" {
        let value = gj::get(body, "tool_choice.name");
        let name = value.str().into_owned();
        if let Some(alias) = rewrite(&name) {
            record(&mut reverse, &name, &alias);
            edits.push((Edit::Alias("tool_choice.name".into(), alias), span(body, &value)));
        }
    }
    // 3. History references.
    let messages = gj::get(body, "messages");
    if messages.exists() && messages.is_array() {
        for (m, msg) in messages.array().iter().enumerate() {
            let content = msg.get("content");
            if !content.exists() || !content.is_array() {
                continue;
            }
            for (i, part) in content.array().iter().enumerate() {
                for (path, value) in references(part) {
                    let name = value.str().into_owned();
                    if let Some(alias) = rewrite(&name) {
                        record(&mut reverse, &name, &alias);
                        edits.push((
                            Edit::Alias(format!("messages.{m}.content.{i}.{path}"), alias),
                            span(body, &value),
                        ));
                    }
                }
            }
        }
    }
    (edits, reverse)
}

/// The tool names one message content part references: each one's path relative to the
/// part, and its value, read while the part is walked rather than looked up by index.
fn references<'a>(part: &gj::Res<'a>) -> Vec<(String, gj::Res<'a>)> {
    let mut found = Vec::new();
    let named = |path: &str| (path.to_owned(), part.get(path));
    match &*part.get("type").str() {
        "tool_use" => found.push(named("name")),
        "tool_reference" => found.push(named("tool_name")),
        "tool_result" => {
            let nested = part.get("content");
            if nested.exists() && nested.is_array() {
                for (n, np) in nested.array().iter().enumerate() {
                    if np.get("type").str() == "tool_reference" {
                        found.push((format!("content.{n}.tool_name"), np.get("tool_name")));
                    }
                }
            }
        }
        "tool_search_tool_result" => {
            let refs = part.get("content.tool_references");
            if refs.exists() && refs.is_array() {
                for (n, rp) in refs.array().iter().enumerate() {
                    if rp.get("type").str() == "tool_reference" {
                        found.push((format!("content.tool_references.{n}.tool_name"), rp.get("tool_name")));
                    }
                }
            }
        }
        // claudeToolChangeNamePath.
        "tool_addition" | "tool_removal" => match &*part.get("tool.type").str() {
            "tool_reference" => found.push(named("tool.name")),
            "tool_definition"
                if part.get("type").str() == "tool_addition"
                    && !is_server_tool_type(&part.get("tool.definition.type").str()) =>
            {
                found.push(named("tool.definition.name"));
            }
            _ => {}
        },
        _ => {}
    }
    found
}

/// `applyClaudeRawJSONEdits` at the values' gjson offsets; `None` when an offset does
/// not point at the value or edits overlap (Go then takes the legacy path).
fn apply_at_offsets(body: &str, edits: &[(Edit, Span)]) -> Option<String> {
    let bytes = body.as_bytes();
    let mut spans = Vec::with_capacity(edits.len());
    for (edit, at) in edits {
        let (path, replacement) = match edit {
            Edit::Raw(path, raw) => (path, raw.clone()),
            // Generated aliases only use [A-Za-z0-9_-]: quoting is sjson's encoding.
            Edit::Alias(path, alias) => (path, format!("\"{alias}\"")),
        };
        let (start, end) = match at {
            Some(at) => *at,
            None => {
                let value = gj::get(bytes, path.as_str());
                let (start, raw) = (value.index, value.raw());
                let end = start + raw.len();
                if raw.is_empty() || end > bytes.len() || &bytes[start..end] != raw {
                    return None;
                }
                (start, end)
            }
        };
        if !body.is_char_boundary(start) {
            return None;
        }
        spans.push((start, end, replacement));
    }
    spans.sort_by_key(|span| span.0);
    // Aliases are longer than the names they replace: size the copy for them.
    let grown: usize = spans
        .iter()
        .map(|(start, end, replacement)| replacement.len().saturating_sub(end - start))
        .sum();
    let mut out = String::with_capacity(body.len() + grown);
    let mut cursor = 0;
    for (start, end, replacement) in spans {
        if start < cursor || !body.is_char_boundary(end) {
            return None;
        }
        out.push_str(&body[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&body[cursor..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_alias_matches_clean_go_capture() {
        let body = r#"{"tools":[{"name":"fixture_lookup","input_schema":{"type":"object"}},{"name":"mcp__fixture__native","input_schema":{}}],"tool_choice":{"type":"tool","name":"fixture_lookup"},"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"fixture_lookup","input":{}}]}]}"#;
        let (out, reverse) = remap(body, "fixture-client-key");
        let alias = "mcp__poem_real__leisure_fixture_lookup";
        assert_eq!(out, body.replace("\"fixture_lookup\"", &format!("\"{alias}\"")));
        assert_eq!(reverse.get(alias).map(String::as_str), Some("fixture_lookup"));
        assert_eq!(
            reverse.get("mcp__fixture__native").map(String::as_str),
            Some("mcp__fixture__native")
        );
        let resolver = Resolver::new(&reverse);
        assert_eq!(resolver.resolve(alias).unwrap().as_deref(), Some("fixture_lookup"));
        assert_eq!(resolver.resolve("mcp__fixture__native").unwrap(), None);
        // Drifted tool word with the same server and semantic suffix still restores.
        assert_eq!(
            resolver
                .resolve("mcp__poem_real__abandon_fixture_lookup")
                .unwrap()
                .as_deref(),
            Some("fixture_lookup")
        );
        assert_eq!(resolver.resolve("mcp__other__x_fixture_lookup").unwrap(), None);
    }

    /// Every name here shortens to the suffix `tool`, so the words run out after 2048.
    #[test]
    fn names_past_a_used_up_suffix_keep_their_own() {
        let names: Vec<String> = (0x4E00..0x4E00 + 20_000)
            .filter_map(char::from_u32)
            .map(String::from)
            .collect();
        let tools: Vec<String> = names.iter().map(|n| format!(r#"{{"name":"{n}"}}"#)).collect();
        let (out, reverse) = remap(&format!(r#"{{"tools":[{}]}}"#, tools.join(",")), "fixture-client-key");
        assert_eq!(reverse.len(), words().len());
        let sent = rawjson::get(&out, "tools").items();
        assert!(sent[2047].get("name").str().ends_with("_tool"));
        assert_eq!(sent[2048].get("name").str(), names[2048]);
        assert_eq!(sent[19_999].get("name").str(), names[19_999]);
    }

    #[test]
    fn many_references_in_one_part_are_all_renamed() {
        let refs = vec![r#"{"type":"tool_reference","tool_name":"fixture_lookup"}"#; 100_000].join(",");
        let body = format!(
            r#"{{"tools":[{{"name":"fixture_lookup"}}],"messages":[{{"role":"user","content":[{{"type":"tool_result","content":[{refs}]}},{{"type":"tool_search_tool_result","content":{{"tool_references":[{refs}]}}}}]}}]}}"#
        );
        let (out, _) = remap(&body, "fixture-client-key");
        let alias = "\"mcp__poem_real__leisure_fixture_lookup\"";
        assert_eq!(out, body.replace("\"fixture_lookup\"", alias));
    }

    /// Every word must have a suffix of its length.
    #[test]
    fn alias_words_are_three_to_eight_letters() {
        assert!(words().iter().all(|w| (3..=8).contains(&w.len())));
    }

    /// v8.0.35 claude_executor_request_remap_test.go (02fc76b1): a caller-owned MCP tool
    /// wrapped in the virtual server, by tool name or by its full name, restores in
    /// buffered and streamed responses; a tool name two declared tools share stays an
    /// error.
    #[test]
    fn caller_mcp_tool_wrapped_in_the_virtual_server_restores_like_go() {
        let server_of = |reverse: &Reverse| {
            let alias = reverse
                .iter()
                .find(|(_, o)| *o == "Bash")
                .map(|(a, _)| a.clone())
                .unwrap();
            alias_server(&alias)
        };
        let recall = "mcp__docs-search__search-pages";
        let body = format!(
            r#"{{"tools":[{{"name":"Bash"}},{{"name":"{recall}"}},{{"name":"mcp__docs-search__search-issues"}}]}}"#
        );
        let (_, reverse) = remap(&body, "wrapped-passthrough-caller");
        let server = server_of(&reverse);
        for wrapped in [
            format!("mcp__{server}__search-pages"),
            format!("mcp__{server}__{recall}"),
        ] {
            let response =
                format!(r#"{{"content":[{{"type":"tool_use","id":"toolu_1","name":"{wrapped}","input":{{}}}}]}}"#);
            let restored = restore_response(&response, &reverse).unwrap();
            assert_eq!(rawjson::string(&restored, "content.0.name"), recall, "{wrapped}");
            let event = format!(
                r#"{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"toolu_1","name":"{wrapped}","input":{{}}}}}}"#
            );
            let restored = restore_event_payload(&event, &reverse).unwrap().unwrap();
            assert_eq!(rawjson::string(&restored, "content_block.name"), recall, "{wrapped}");
        }
        let body = r#"{"tools":[{"name":"Bash"},{"name":"mcp__a__query"},{"name":"mcp__b__query"}]}"#;
        let (_, reverse) = remap(body, "wrapped-ambiguous-caller");
        let server = server_of(&reverse);
        let response = format!(
            r#"{{"content":[{{"type":"tool_use","id":"toolu_1","name":"mcp__{server}__query","input":{{}}}}]}}"#
        );
        let error = restore_response(&response, &reverse).unwrap_err();
        assert!(error.contains("matches multiple declared tools"), "{error}");
        // A full caller name that names no declared tool stays unrestored.
        let resolver = Resolver::new(&reverse);
        assert_eq!(
            resolver.resolve(&format!("mcp__{server}__mcp__c__query")).unwrap(),
            None
        );
    }
}
