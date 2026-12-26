//! Restoring aliased tool names in responses.

use super::*;

pub(super) struct Parts {
    pub(super) server: String,
    pub(super) semantic: String,
}

/// `parseClaudeMCPAlias`: (server, tool ID, semantic suffix).
pub(in crate::claude) fn alias_parts(name: &str) -> Option<(&str, &str, &str)> {
    if !is_mcp_name(name) {
        return None;
    }
    let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
    let (tool_id, semantic) = tool.split_once('_')?;
    (!server.is_empty() && !tool_id.is_empty() && !semantic.is_empty()).then_some((server, tool_id, semantic))
}

fn parse_alias(name: &str) -> Option<Parts> {
    alias_parts(name).map(|(server, _, semantic)| Parts {
        server: server.into(),
        semantic: semantic.into(),
    })
}

pub(super) fn alias_server(name: &str) -> String {
    name.strip_prefix("mcp__")
        .and_then(|r| r.split_once("__"))
        .map(|(s, _)| s.to_owned())
        .unwrap_or_default()
}

/// Restores aliases the model may echo exactly, with a repeated server prefix, or
/// with a drifted tool word. Ambiguity is a request error, never a guess.
pub(crate) struct Resolver<'a> {
    exact: &'a Reverse,
    pub(super) aliases: Vec<(String, String, Parts)>,
    servers: HashSet<String>,
    passthroughs: Vec<String>,
}

impl<'a> Resolver<'a> {
    pub fn new(reverse: &'a Reverse) -> Self {
        let mut r = Self {
            exact: reverse,
            aliases: Vec::new(),
            servers: HashSet::new(),
            passthroughs: Vec::new(),
        };
        for (alias, original) in reverse {
            if alias == original {
                r.passthroughs.push(original.clone());
            } else if let Some(parts) = parse_alias(alias) {
                r.servers.insert(parts.server.clone());
                r.aliases.push((alias.clone(), original.clone(), parts));
            }
        }
        r
    }

    /// `Ok(Some(original))` to rewrite, `Ok(None)` to leave unchanged.
    pub fn resolve(&self, name: &str) -> Result<Option<String>, String> {
        if let Some(original) = self.exact.get(name) {
            return Ok((original != name).then(|| original.clone()));
        }
        let server = alias_server(name);
        if !self.servers.contains(&server) {
            return Ok(None);
        }
        let prefix = format!("mcp__{server}__");
        let mut normalized = name.to_owned();
        let mut suffix = name.strip_prefix(&prefix).unwrap_or(name).to_owned();
        while let Some(stripped) = suffix.strip_prefix(&format!("{server}__")) {
            suffix = stripped.to_owned();
            normalized = format!("{prefix}{suffix}");
            if let Some(original) = self.exact.get(&normalized) {
                return Ok(Some(original.clone()));
            }
        }
        let matches: Vec<_> = self
            .aliases
            .iter()
            .filter(|(alias, _, p)| p.server == server && name.ends_with(alias.as_str()))
            .collect();
        match matches.len() {
            1 => return Ok(Some(matches[0].1.clone())),
            n if n > 1 => {
                return Err(format!(
                    "cannot restore Claude OAuth MCP tool alias {name:?}: matched multiple declared aliases"
                ));
            }
            _ => {}
        }
        let mut matched: Vec<&String> = Vec::new();
        if let Some(parts) = parse_alias(&normalized) {
            matched.extend(
                self.aliases
                    .iter()
                    .filter(|(_, _, p)| p.server == parts.server && p.semantic == parts.semantic)
                    .map(|(_, o, _)| o),
            );
        }
        if matched.is_empty() {
            let suffix_matches: Vec<_> = self
                .aliases
                .iter()
                .filter(|(_, _, p)| p.server == server && normalized.ends_with(&format!("_{}", p.semantic)))
                .collect();
            if suffix_matches.len() == 1 {
                matched.push(&suffix_matches[0].1);
            } else if suffix_matches.len() > 1 {
                let mut longest = suffix_matches[0];
                let mut tie = false;
                for c in &suffix_matches[1..] {
                    if c.2.semantic.len() > longest.2.semantic.len() {
                        longest = c;
                        tie = false;
                    } else if c.2.semantic.len() == longest.2.semantic.len() {
                        tie = true;
                    }
                }
                if tie {
                    return Err(format!(
                        "cannot restore Claude OAuth MCP tool alias {name:?}: semantic suffix matches multiple declared tools"
                    ));
                }
                matched.push(&longest.1);
            }
        }
        match matched.len() {
            1 => return Ok(Some(matched[0].clone())),
            n if n > 1 => {
                return Err(format!(
                    "cannot restore Claude OAuth MCP tool alias {name:?}: semantic suffix matches multiple declared tools"
                ));
            }
            _ => {}
        }
        if !self.passthroughs.is_empty() {
            // v8.0.35 02fc76b1: the model kept the caller's full tool name, `mcp__`
            // included, under the virtual server (`mcp__<virtual>__mcp__<server>__<tool>`).
            if !suffix.is_empty() && self.passthroughs.contains(&suffix) {
                return Ok(Some(suffix));
            }
            let reprefixed = format!("mcp__{suffix}");
            if self.exact.get(&reprefixed).is_some_and(|o| *o == reprefixed) {
                return Ok(Some(reprefixed));
            }
            let found: Vec<_> = self
                .passthroughs
                .iter()
                .filter(|pt| {
                    let tool = pt
                        .strip_prefix("mcp__")
                        .and_then(|r| r.split_once("__"))
                        .map_or(pt.as_str(), |(_, t)| t);
                    tool == suffix
                })
                .collect();
            match found.len() {
                1 => return Ok(Some(found[0].clone())),
                n if n > 1 => {
                    return Err(format!(
                        "cannot restore Claude OAuth MCP tool alias {name:?}: passthrough tool suffix matches multiple declared tools"
                    ));
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

/// `reverseRemapOAuthToolNames` on a buffered Messages response.
pub(crate) fn restore_response(body: &str, reverse: &Reverse) -> Result<String, String> {
    if reverse.is_empty() {
        return Ok(body.to_owned());
    }
    let content = rawjson::get(body, "content");
    if content.kind() != gjson::Kind::Array {
        return Ok(body.to_owned());
    }
    let resolver = Resolver::new(reverse);
    let mut paths = Vec::new();
    for (i, part) in content.array().iter().enumerate() {
        match part.get("type").str() {
            "tool_use" => paths.push(format!("content.{i}.name")),
            "tool_reference" => paths.push(format!("content.{i}.tool_name")),
            "tool_result" => {
                let nested = part.get("content");
                if nested.kind() == gjson::Kind::Array {
                    for (n, np) in nested.array().iter().enumerate() {
                        if np.get("type").str() == "tool_reference" {
                            paths.push(format!("content.{i}.content.{n}.tool_name"));
                        }
                    }
                }
            }
            "tool_search_tool_result" => {
                let refs = part.get("content.tool_references");
                if refs.kind() == gjson::Kind::Array {
                    for (n, rp) in refs.array().iter().enumerate() {
                        if rp.get("type").str() == "tool_reference" {
                            paths.push(format!("content.{i}.content.tool_references.{n}.tool_name"));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = body.to_owned();
    for path in paths {
        let name = rawjson::string(&out, &path);
        if let Some(original) = resolver.resolve(&name)? {
            out = rawjson::set_str(&out, &path, &original);
        }
    }
    Ok(out)
}

/// `reverseRemapOAuthToolNamesFromStreamLine` for one `data:` payload. Returns the
/// rewritten JSON payload when a name changed.
pub(crate) fn restore_event_payload(payload: &str, reverse: &Reverse) -> Result<Option<String>, String> {
    if reverse.is_empty() {
        return Ok(None);
    }
    // Most events have no content block, so the member is looked up before the payload is validated.
    let block = rawjson::get(payload, "content_block");
    if !block.exists() || !rawjson::valid(payload) {
        return Ok(None);
    }
    let resolver = Resolver::new(reverse);
    let paths: Vec<String> = match block.get("type").str() {
        "tool_use" => vec!["content_block.name".into()],
        "tool_reference" => vec!["content_block.tool_name".into()],
        "tool_search_tool_result" => {
            let refs = block.get("content.tool_references");
            if refs.kind() != gjson::Kind::Array {
                return Ok(None);
            }
            refs.array()
                .iter()
                .enumerate()
                .filter(|(_, r)| r.get("type").str() == "tool_reference")
                .map(|(n, _)| format!("content_block.content.tool_references.{n}.tool_name"))
                .collect()
        }
        _ => return Ok(None),
    };
    let mut out = payload.to_owned();
    let mut changed = false;
    for path in paths {
        let name = rawjson::string(&out, &path);
        if let Some(original) = resolver.resolve(&name)? {
            out = rawjson::set_str(&out, &path, &original);
            changed = true;
        }
    }
    Ok(changed.then_some(out))
}
