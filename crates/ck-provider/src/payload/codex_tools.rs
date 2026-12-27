//! Normalizing integer types in Codex tool schemas.

use super::*;

/// Go `IsCodexUserAgent`: the first non-empty User-Agent contains `codex`.
pub fn is_codex_user_agent(headers: &HeaderMap) -> bool {
    headers
        .get_all(http::header::USER_AGENT)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_owned())
        .find(|v| !v.is_empty())
        .is_some_and(|ua| ua.go_lower().contains("codex"))
}

/// `codexClientToolIntegerFields` and `matchCodexTargetTool`: the Codex client tools
/// whose `number` parameters Codex deserializes as integers. Fields are paths under
/// `parameters.properties`, not recursive names. A namespaced tool arrives as
/// `namespace__name`.
fn codex_integer_fields(tool: &str) -> &'static [&'static str] {
    let base = tool.trim();
    let base = base
        .strip_prefix("functions__")
        .or_else(|| base.strip_prefix("collab__"))
        .unwrap_or(base);
    let base = match base {
        "multi_agent_v1__wait_agent" | "collaboration__wait_agent" => "wait_agent",
        "collaboration__get_channels"
        | "collaboration__list_threads"
        | "collaboration__search_posts"
        | "collaboration__read_thread"
        | "collaboration__read_post" => &base["collaboration__".len()..],
        other => other,
    };
    match base {
        "exec_command" => &["yield_time_ms", "max_output_tokens", "timeout_ms"],
        "write_stdin" => &["session_id", "yield_time_ms", "max_output_tokens"],
        "sleep" => &["duration_ms"],
        "wait_agent" => &["timeout_ms"],
        "wait" => &["yield_time_ms", "max_tokens"],
        "tool_search" => &["limit"],
        "test_sync_tool" => &[
            "sleep_before_ms",
            "sleep_after_ms",
            "participants",
            "timeout_ms",
            "barrier.properties.participants",
            "barrier.properties.timeout_ms",
        ],
        "create_goal" => &["token_budget"],
        "get_channels" | "history__list_windows" | "history__search_contents" => &["limit"],
        "list_threads" | "search_posts" | "read_thread" => &["limit", "max_chars_per_post"],
        "read_post" | "history__read_item" => &["offset_chars", "limit_chars"],
        "memories__list" | "notes__list_files_by_prefix" => &["max_results"],
        "memories__read" => &["line_offset", "max_lines"],
        "memories__search" => &["context_lines", "max_results"],
        "history__list_items" => &["limit", "max_chars_per_item"],
        // Codex declares signed line numbers in the first nullable union branch.
        "notes__read_file" => &["start_line", "stop_line", "start_line.anyOf.0", "stop_line.anyOf.0"],
        "notes__search_contents" => &["max_matches_per_file", "max_files"],
        "image_gen__imagegen" => &["num_last_images_to_include"],
        "web__run" => &[
            "search_query.items.properties.recency",
            "image_query.items.properties.recency",
            "open.items.properties.lineno",
            "click.items.properties.id",
            "screenshot.items.properties.pageno",
            "weather.items.properties.duration",
            "sports.items.properties.num_games",
        ],
        _ => &[],
    }
}

/// Far past any namespace in the table above. Every nested tool's name is built from its
/// namespace's, so a longer one is left alone rather than copied once per tool. Leading space does not count:
/// the lookup trims it.
const MAX_NAMESPACE: usize = 256;

/// Go `NormalizeCodexToolIntegerTypes`: for Codex clients, `number` (also inside a type
/// list) becomes `integer` on known Codex tool parameters, in OpenAI, Claude
/// `input_schema`, Gemini `function_declarations` and namespace tools, top-level and in
/// `input[].additional_tools`. Unchanged tools keep their bytes.
pub fn normalize_codex_tool_integer_types(body: &[u8], headers: &HeaderMap) -> Vec<u8> {
    if body.is_empty() || !is_codex_user_agent(headers) {
        return body.to_vec();
    }
    normalize_owned(body.to_vec())
}

pub(super) fn normalize_owned(mut body: Vec<u8>) -> Vec<u8> {
    let tools = json::get(&body, "tools");
    if let Some(updated) = normalize_tool_array(&tools, "")
        && let Ok(next) = json::try_set_raw(&body, "tools", updated)
    {
        body = next;
    }
    let input = json::get(&body, "input");
    let updated = rewrite_elements(&input, |item| {
        if *item.get("type").str() != *"additional_tools" {
            return None;
        }
        let tools = normalize_tool_array(&item.get("tools"), "")?;
        json::try_set_raw(item.raw(), "tools", tools).ok()
    });
    if let Some(updated) = updated
        && let Ok(next) = json::try_set_raw(&body, "input", updated)
    {
        body = next;
    }
    body
}

/// Rewrites changed elements of a tool array, copying the bytes between them verbatim.
fn normalize_tool_array(tools: &Res<'_>, namespace: &str) -> Option<Vec<u8>> {
    rewrite_elements(tools, |tool| normalize_tool(tool, namespace))
}

fn normalize_tool(tool: &Res<'_>, namespace: &str) -> Option<Vec<u8>> {
    if *tool.get("type").str() == *"namespace" {
        // One namespace level; its name qualifies the nested tools.
        let name = tool.get("name").str().trim_start().to_owned();
        if !namespace.is_empty() || name.is_empty() || name.len() > MAX_NAMESPACE {
            return None;
        }
        let updated = normalize_tool_array(&tool.get("tools"), &name)?;
        return json::try_set_raw(tool.raw(), "tools", updated).ok();
    }
    for key in ["function_declarations", "functionDeclarations"] {
        let decls = tool.get(key);
        if decls.is_array() {
            let updated = normalize_tool_array(&decls, namespace)?;
            return json::try_set_raw(tool.raw(), key, updated).ok();
        }
    }
    let mut name = tool.get("name").str().into_owned();
    let mut params = tool.get("parameters");
    let mut path = "parameters";
    if !params.is_object() {
        let function = tool.get("function.parameters");
        let schema = tool.get("input_schema");
        let json_schema = tool.get("parametersJsonSchema");
        if function.is_object() {
            path = "function.parameters";
            params = function;
            if name.is_empty() {
                name = tool.get("function.name").str().into_owned();
            }
        } else if schema.is_object() {
            path = "input_schema";
            params = schema;
        } else if json_schema.is_object() {
            path = "parametersJsonSchema";
            params = json_schema;
        } else {
            return None;
        }
    }
    if !namespace.is_empty() {
        name = format!("{namespace}__{name}");
    }
    let fields = codex_integer_fields(&name);
    if fields.is_empty() {
        return None;
    }
    let updated = normalize_integer_params(&params, fields)?;
    json::try_set_raw(tool.raw(), path, updated).ok()
}

fn normalize_integer_params(params: &Res<'_>, fields: &[&str]) -> Option<Vec<u8>> {
    let mut updated = params.raw().to_vec();
    let mut changed = false;
    let properties = json::get(&updated, "properties").into_owned();
    if !properties.is_object() {
        return None;
    }
    for field in fields {
        let kind = properties.get(field).get("type");
        let path = format!("properties.{field}.type");
        if kind.kind == Kind::String && *kind.str() == *"number" {
            changed |= json::set_str(&mut updated, &path, "integer");
        } else if kind.is_array() {
            let (mut types, mut seen) = (Vec::new(), HashSet::new());
            let mut has_number = false;
            for item in kind.array() {
                let mut t = item.str().into_owned();
                if t == "number" {
                    has_number = true;
                    t = "integer".into();
                }
                if seen.insert(t.clone()) {
                    types.push(t);
                }
            }
            if has_number {
                changed |= json::set_raw(&mut updated, &path, json::quote_all(&types));
            }
        }
    }
    changed.then_some(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_tool_normalization_keeps_unedited_bytes_and_buffer() {
        let original =
            br#"{ "input": [ { "type": "additional_tools", "tools": [ { "name": "other" } ] }, {"value":1.00} ] }"#
                .to_vec();
        let ptr = original.as_ptr();
        let unchanged = normalize_owned(original);
        assert_eq!(ptr, unchanged.as_ptr());
        let body = br#"{"input": [ {"type":"additional_tools","tools":[{"name":"sleep","parameters":{"properties":{"duration_ms":{"type":"number"}}}}]}, {"value":1.00} ]}"#;
        let out = normalize_owned(body.to_vec());
        let want = str::from_utf8(body).unwrap().replace("number", "integer");
        assert_eq!(out, want.as_bytes());
    }
}
