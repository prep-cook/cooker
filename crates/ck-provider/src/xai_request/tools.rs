//! Tool and namespace schema normalization.

use super::*;

/// Grok version prefix of a model name (`xaiParseGrokVersionPrefix`).
fn grok_version(rest: &str) -> Option<(i64, i64)> {
    let bytes = rest.as_bytes();
    let i = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if i == 0 {
        return None;
    }
    let major: i64 = rest[..i].parse().ok()?;
    if i == bytes.len() || bytes[i] != b'.' {
        return Some((major, -1));
    }
    let j = i + 1 + bytes[i + 1..].iter().take_while(|b| b.is_ascii_digit()).count();
    if j == i + 1 {
        return Some((major, -1));
    }
    Some((major, rest[i + 1..j].parse().ok()?))
}

/// `xaiSupportsNativeImageGeneration`: grok-4.6 and newer, but not the 4.20 line.
fn supports_native_image_generation(model: &str) -> bool {
    let name = parse_suffix(model).model_name.trim().go_lower();
    let name = name.rsplit_once('/').map_or(name.as_str(), |(_, n)| n);
    let Some(rest) = name.strip_prefix("grok-") else {
        return false;
    };
    if rest == "4.20" || rest.starts_with("4.20-") {
        return false;
    }
    let Some((major, minor)) = grok_version(rest) else {
        return false;
    };
    (major, minor.max(0)) >= (4, 6)
}

/// `xaiCountFlattenedTools`.
fn count_flattened(tools: &Res<'_>) -> usize {
    if !tools.is_array() {
        return 0;
    }
    tools
        .array()
        .iter()
        .map(|tool| match &*tool.get("type").bytes() {
            b"namespace" => {
                let nested = tool.get("tools");
                if nested.is_array() { nested.array().len() } else { 1 }
            }
            b"tool_search" => 0,
            _ => 1,
        })
        .sum()
}

/// `xaiShouldFoldNamespaceTools`: more than 200 tools once namespaces are flattened.
pub(super) fn should_fold_namespace_tools(body: &[u8], will_inject: bool) -> bool {
    let mut count = count_flattened(&gj::get(body, "tools"));
    let input = gj::get(body, "input");
    if input.is_array() {
        for item in input.array() {
            if &*item.get("type").bytes() == b"additional_tools" {
                count += count_flattened(&item.get("tools"));
            }
        }
    }
    if will_inject && !response::request_has_native_x_search(body) && !requires_hosted_tool_only_any(body) {
        count += 1;
    }
    count > 200
}

/// Go `json.Marshal` of a string.
fn json_str(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    gj::marshal_str(&mut out, s.as_bytes(), true);
    out
}

/// `util.InlineLocalRefs` with `$defs` and `definitions` dropped, as a string.
fn inlined_parameters(raw: &str) -> String {
    let inlined = crate::gemini_schema::inline_local_refs(raw.as_bytes());
    if !gj::valid(&inlined) {
        return String::from_utf8_lossy(&inlined).into_owned();
    }
    let mut cleaned = inlined;
    for key in ["$defs", "definitions"] {
        if gj::get(&cleaned, key).exists() {
            gj::delete(&mut cleaned, key);
        }
    }
    String::from_utf8_lossy(&cleaned).into_owned()
}

/// `buildXAINamespaceDispatcherTool`: one function standing for a whole namespace when
/// the flattened tool list would exceed xAI's limit. Built as Go's `json.Marshal` of a
/// map writes it: sorted keys, HTML-escaped strings.
fn namespace_dispatcher_tool(tool: &Res<'_>) -> Option<Vec<u8>> {
    let namespace = text(&tool.get("name"));
    if namespace.is_empty() {
        return None;
    }
    let description = text(&tool.get("description"));
    let mut names = Vec::new();
    let mut entries = Vec::new();
    let nested = tool.get("tools");
    if nested.is_array() {
        for child in nested.array() {
            let child_name = text(&child.get("name"));
            if child_name.is_empty() {
                continue;
            }
            names.push(child_name.clone());
            let child_description = text(&child.get("description"));
            let mut params = child.get("parameters");
            if !params.exists() {
                params = child.get("input_schema");
            }
            let mut param_str = String::new();
            if params.exists() && !params.raw().is_empty() {
                let raw = String::from_utf8_lossy(params.raw()).trim().to_owned();
                if !raw.is_empty() && raw != "{}" && raw != r#"{"type":"object","properties":{}}"# {
                    param_str = inlined_parameters(&raw);
                }
            }
            entries.push(match (child_description.is_empty(), param_str.is_empty()) {
                (false, false) => format!("- {child_name}: {child_description}\n  Parameters: {param_str}"),
                (false, true) => format!("- {child_name}: {child_description}"),
                (true, false) => format!("- {child_name}\n  Parameters: {param_str}"),
                (true, true) => format!("- {child_name}"),
            });
        }
    }
    let full = if !entries.is_empty() {
        let catalog = format!("Available tools in this namespace:\n{}", entries.join("\n"));
        if description.is_empty() {
            format!("Tools in namespace {namespace}.\n\n{catalog}")
        } else {
            format!("{description}\n\n{catalog}")
        }
    } else if description.is_empty() {
        format!("Tools in namespace {namespace}.")
    } else {
        description
    };
    let mut name_prop = BTreeMap::new();
    name_prop.insert(
        "description",
        json_str(&format!("Child tool name to execute in namespace {namespace}")),
    );
    if !names.is_empty() {
        let quoted: Vec<Vec<u8>> = names.iter().map(|n| json_str(n)).collect();
        name_prop.insert("enum", gj::join(&quoted));
    }
    name_prop.insert("type", json_str("string"));
    let object = |fields: BTreeMap<&str, Vec<u8>>| {
        let parts: Vec<Vec<u8>> = fields
            .into_iter()
            .map(|(k, v)| [json_str(k), b":".to_vec(), v].concat())
            .collect();
        [b"{".to_vec(), parts.join(&b","[..]), b"}".to_vec()].concat()
    };
    let arguments = object(BTreeMap::from([
        ("additionalProperties", b"true".to_vec()),
        (
            "description",
            json_str("Arguments object matching the parameter schema of the selected child tool"),
        ),
        ("type", json_str("object")),
    ]));
    let properties = object(BTreeMap::from([("arguments", arguments), ("name", object(name_prop))]));
    let parameters = object(BTreeMap::from([
        ("properties", properties),
        ("required", gj::join(&[json_str("name")])),
        ("type", json_str("object")),
    ]));
    Some(object(BTreeMap::from([
        ("description", json_str(&full)),
        ("name", json_str(&namespace)),
        ("parameters", parameters),
        ("type", json_str(FUNCTION)),
    ])))
}

/// `normalizeXAIToolsWithFold`: top-level tools and every `additional_tools` input item.
pub(super) fn normalize_tools(body: Vec<u8>, fold: bool) -> Vec<u8> {
    if !gj::valid(&body) {
        return body;
    }
    let keep_image = supports_native_image_generation(&gj::get(&body, "model").str());
    let original = body.clone();
    let mut body = body;
    let tools = gj::get(&body, "tools");
    if tools.is_array() {
        match normalize_tool_array(&tools, keep_image, fold) {
            None => return original,
            Some(None) => {}
            Some(Some(filtered)) => {
                drop(tools);
                if !gj::set_raw(&mut body, "tools", filtered) {
                    return original;
                }
            }
        }
    }
    let mut failed = false;
    response::edit_elements(&mut body, "input", |item| {
        let tools = item.get("tools");
        if &*item.get("type").bytes() != b"additional_tools" || !tools.is_array() {
            return None;
        }
        let Some(filtered) = normalize_tool_array(&tools, keep_image, fold) else {
            failed = true;
            return None;
        };
        let mut updated = item.raw().to_vec();
        failed |= !gj::set_raw(&mut updated, "tools", filtered?);
        Some(updated)
    });
    if failed { original } else { body }
}

/// `normalizeXAIToolArray`: `None` on failure, `Some(None)` when unchanged.
fn normalize_tool_array(tools: &Res<'_>, keep_image: bool, fold: bool) -> Option<Option<Vec<u8>>> {
    let mut filtered = Vec::new();
    let mut changed = false;
    for tool in tools.array() {
        if &*tool.get("type").bytes() == NAMESPACE.as_bytes() {
            changed = true;
            if fold {
                if let Some(dispatcher) = namespace_dispatcher_tool(&tool) {
                    filtered.push(dispatcher);
                }
                continue;
            }
            let namespace = tool.get("name").str().into_owned();
            let nested = tool.get("tools");
            if nested.is_array() {
                for child in nested.array() {
                    let (raw, child_changed) = normalize_tool(&child, &namespace, keep_image)?;
                    changed |= child_changed;
                    if !raw.is_empty() {
                        filtered.push(raw);
                    }
                }
            }
            continue;
        }
        let (raw, tool_changed) = normalize_tool(&tool, "", keep_image)?;
        changed |= tool_changed;
        if !raw.is_empty() {
            filtered.push(raw);
        }
    }
    Some(changed.then(|| gj::join(&filtered)))
}

/// `xaiSchemaTypeIsObjectOnly`.
fn schema_type_object_only(t: &Res<'_>) -> bool {
    if t.kind == Kind::String {
        return t.str().trim().go_eq_fold("object");
    }
    if !t.is_array() {
        return false;
    }
    let all = t.array();
    !all.is_empty()
        && all
            .iter()
            .all(|x| x.kind == Kind::String && x.str().trim().go_eq_fold("object"))
}

/// `isXAICodexAppAutomationUpdate`.
fn is_codex_app_automation_update(tool: &str, namespace: &str) -> bool {
    let fold = |a: &str, b: &str| a.go_eq_fold(b);
    let namespace = namespace.trim();
    let namespace = namespace.strip_prefix("mcp__").unwrap_or(namespace);
    let tool = tool.trim();
    let tool = tool.strip_prefix("mcp__").unwrap_or(tool);
    if fold(tool, AUTOMATION_UPDATE) && (fold(namespace, CODEX_APP_NAMESPACE) || fold(namespace, "codex_apps")) {
        return true;
    }
    fold(tool, &format!("{CODEX_APP_NAMESPACE}__{AUTOMATION_UPDATE}"))
        || fold(tool, &format!("codex_apps__{AUTOMATION_UPDATE}"))
}

/// `xaiFunctionParametersNeedSimplification`.
fn parameters_need_simplification(tool: &Res<'_>, namespace: &str) -> bool {
    let t = text(&tool.get("type"));
    let is_function = t.go_eq_fold(FUNCTION);
    if !is_function && !t.go_eq_fold(CUSTOM) {
        return false;
    }
    if is_function && is_codex_app_automation_update(&text(&tool.get("name")), namespace) {
        return true;
    }
    let parameters = tool.get("parameters");
    ["anyOf", "oneOf"].iter().any(|union| {
        let u = parameters.get(union);
        u.is_array()
            && u.array()
                .iter()
                .any(|branch| branch.get("$ref").exists() || !schema_type_object_only(&branch.get("type")))
    })
}

/// `normalizeXAIObjectRootUnionBranchTypes`: untyped branches of an object root union get
/// `"type":"object"`. The tool and whether it changed.
fn object_root_union_branch_types(mut tool: Vec<u8>) -> (Vec<u8>, bool) {
    let object_root = {
        let root_type = gj::get(&tool, "parameters.type");
        root_type.kind == Kind::String && &*root_type.bytes() == b"object"
    };
    if !object_root {
        return (tool, false);
    }
    let mut changed = false;
    for union in ["parameters.anyOf", "parameters.oneOf"] {
        response::edit_elements(&mut tool, union, |branch| {
            if !branch.is_object() || branch.get("type").exists() || branch.get("$ref").exists() {
                return None;
            }
            let mut updated = branch.raw().to_vec();
            changed |= gj::set_str(&mut updated, "type", "object");
            Some(updated)
        });
    }
    (tool, changed)
}

/// `normalizeXAITool`: `None` on failure; an empty raw drops the tool.
fn normalize_tool(tool: &Res<'_>, namespace: &str, keep_image: bool) -> Option<(Vec<u8>, bool)> {
    let mut tool_type = tool.get("type").str().into_owned();
    if tool_type == TOOL_SEARCH || (tool_type == IMAGE_GENERATION && !keep_image) {
        return Some((Vec::new(), true));
    }
    let mut changed = false;
    let mut raw = tool.raw().to_vec();
    // The schema view the later checks read (Go re-parses only after schema edits).
    let mut schema = raw.clone();
    if tool_type == FUNCTION || tool_type == CUSTOM {
        let params = tool.get("parameters");
        if params.exists() {
            let inlined = crate::gemini_schema::inline_local_refs(params.raw());
            if inlined != params.raw()
                && let Ok(mut updated) = gj::try_set_raw(&raw, "parameters", &inlined)
            {
                for key in ["parameters.$defs", "parameters.definitions"] {
                    if gj::get(&updated, key).exists() {
                        gj::delete(&mut updated, key);
                    }
                }
                raw = updated;
                schema = raw.clone();
                changed = true;
            }
        }
        let (updated, schema_changed) = object_root_union_branch_types(raw);
        raw = updated;
        if schema_changed {
            schema = raw.clone();
            changed = true;
        }
    }
    if tool_type == CUSTOM {
        raw = gj::try_set_str(&raw, "type", FUNCTION).ok()?;
        tool_type = FUNCTION.into();
        changed = true;
    }
    if tool_type == WEB_SEARCH {
        // web_search options the xAI Responses API rejects with "Argument not
        // supported" (Go bbfd7886); the ones it accepts are forwarded as is.
        for field in ["external_web_access", "search_context_size"] {
            if gj::get(&raw, field).exists() {
                raw = gj::try_delete(&raw, field).ok()?;
                changed = true;
            }
        }
    }
    let schema = gj::parse(&schema);
    if tool_type == FUNCTION && !schema.get("parameters").exists() {
        raw = gj::try_set_raw(&raw, "parameters", r#"{"type":"object","properties":{}}"#).ok()?;
        changed = true;
    }
    if tool_type == FUNCTION && parameters_need_simplification(&schema, namespace) {
        raw = gj::try_set_raw(&raw, "parameters", SAFE_FUNCTION_PARAMETERS).ok()?;
        let strict = tool.get("strict");
        if strict.exists() && strict.bool() {
            raw = gj::try_set_raw(&raw, "strict", "false").ok()?;
        }
        changed = true;
    }
    if tool_type == FUNCTION && !namespace.trim().is_empty() {
        let qualified = response::qualify(namespace, &tool.get("name").str());
        if qualified.is_empty() {
            return None;
        }
        raw = gj::try_set_str(&raw, "name", qualified).ok()?;
        changed = true;
    }
    Some((raw, changed))
}

/// The names of the function tools declared at the top level or in `additional_tools` items,
/// collected once: each call in the history looks its name up (Go `xaiHasFunctionToolNamed`).
pub(super) fn function_tool_names(body: &[u8]) -> HashSet<Vec<u8>> {
    let mut names = HashSet::new();
    let mut collect = |tools: Res<'_>| {
        for tool in tools.array() {
            let name = tool.get("name").bytes();
            if &*tool.get("type").bytes() == FUNCTION.as_bytes() && !name.is_empty() {
                names.insert(name.into_owned());
            }
        }
    };
    let tools = gj::get(body, "tools");
    if tools.is_array() {
        collect(tools);
    }
    let input = gj::get(body, "input");
    if input.is_array() {
        for item in input.array() {
            if &*item.get("type").bytes() == b"additional_tools" {
                collect(item.get("tools"));
            }
        }
    }
    names
}

/// `promoteXAIAdditionalTools`: Responses Lite `additional_tools` input items move into
/// the top-level tools; xAI rejects the item type.
pub(super) fn promote_additional_tools(body: Vec<u8>) -> Vec<u8> {
    if !gj::valid(&body) {
        return body;
    }
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let items = input.array();
    let mut remaining = Vec::new();
    let mut promoted = Vec::new();
    for item in &items {
        if &*item.get("type").bytes() != b"additional_tools" {
            remaining.push(item.raw().to_vec());
            continue;
        }
        promoted.extend(item.get("tools").array().iter().map(|t| t.raw().to_vec()));
    }
    if remaining.len() == items.len() {
        return body;
    }
    let Ok(updated) = gj::try_set_raw(&body, "input", response::marshal_raw(&remaining)) else {
        return body;
    };
    if promoted.is_empty() {
        return updated;
    }
    let top = gj::get(&updated, "tools");
    let mut tools: Vec<Vec<u8>> = if top.is_array() {
        top.array().iter().map(|t| t.raw().to_vec()).collect()
    } else {
        Vec::new()
    };
    tools.extend(promoted);
    gj::try_set_raw(&updated, "tools", response::marshal_raw(&tools)).unwrap_or(body)
}
