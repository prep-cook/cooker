//! Normalization of the apply_patch tool in requests.

use super::*;

/// The winning declaration for one qualified tool name.
#[derive(Clone, Default)]
pub(super) struct Tool {
    pub(super) name: Vec<u8>,
    pub(super) local_name: Vec<u8>,
    pub(super) namespace: Vec<u8>,
    /// applypatch.IsCustomTool on the declaration.
    pub(super) patch: bool,
}

/// util.CollectResponsesToolWinners over `raw`.
pub(super) fn winner_tools(raw: &[u8]) -> HashMap<Vec<u8>, Tool> {
    let root = gj::parse(raw);
    let descriptors = responses_tools::descriptors(&root);
    responses_tools::winners(&descriptors)
        .into_iter()
        .map(|(name, order)| {
            let d = &descriptors[order];
            let tool = Tool {
                name: name.clone(),
                local_name: d.local_name.clone(),
                namespace: d.namespace.clone(),
                patch: apply_patch::is_custom_tool(&d.tool),
            };
            (name, tool)
        })
        .collect()
}

/// common.JoinRawArray.
pub(super) fn join_raw_array(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![b'['];
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(item);
    }
    out.push(b']');
    out
}

pub(super) fn str_of(r: &Res<'_>) -> Vec<u8> {
    r.bytes().into_owned()
}

// ---------------------------------------------------------------------------------------
// Request normalization

/// translator/common NormalizeApplyPatchResponsesRequest: the winning custom `apply_patch`
/// declaration (top-level, `additional_tools` or namespace child) becomes a function with
/// an `input` string parameter, losing duplicates of a patch name are dropped, custom patch
/// history becomes `function_call`/`function_call_output`, and a custom tool choice of the
/// patch tool becomes a function choice.
pub fn normalize_request(raw: &[u8]) -> Result<Vec<u8>, String> {
    if !gj::valid(raw) {
        return Err("invalid Responses request JSON".into());
    }
    let root = gj::parse(raw);
    let descriptors = responses_tools::descriptors(&root);
    let winners = responses_tools::winners(&descriptors);
    let affected: HashSet<Vec<u8>> = descriptors
        .iter()
        .filter(|d| apply_patch::is_custom_tool(&d.tool))
        .map(|d| d.name.clone())
        .collect();
    let normalize_tools = |tools: &Res<'_>, namespace: &[u8]| -> Vec<u8> {
        fn walk(
            tools: &Res<'_>,
            namespace: &[u8],
            winners: &HashMap<Vec<u8>, usize>,
            affected: &HashSet<Vec<u8>>,
            descriptors: &[responses_tools::Descriptor<'_>],
        ) -> Vec<u8> {
            let mut items = vec![];
            for tool in tools.array() {
                let mut item = tool.raw.to_vec();
                if &*tool.get("type").bytes() == b"namespace" {
                    for key in ["tools", "children"] {
                        let children = tool.get(key);
                        if children.is_array() {
                            let normalized = walk(&children, &tool.get("name").bytes(), winners, affected, descriptors);
                            gj::set_raw(&mut item, key, normalized);
                            break;
                        }
                    }
                } else {
                    let mut name = str_of(&tool.get("name"));
                    if name.is_empty() {
                        name = str_of(&tool.get("function.name"));
                    }
                    let qualified = qualify_namespace_name(namespace, &name);
                    if let Some(&winner) = winners.get(&qualified)
                        && affected.contains(&qualified)
                    {
                        if descriptors[winner].tool.index != tool.index {
                            continue;
                        }
                        if apply_patch::is_custom_tool(&tool) {
                            gj::set_str(&mut item, "type", "function");
                            gj::set_str(&mut item, "description", apply_patch::description(&tool));
                            gj::set_raw(&mut item, "parameters", apply_patch::PARAMETERS);
                            gj::delete(&mut item, "format");
                        }
                    }
                }
                items.push(item);
            }
            join_raw_array(&items)
        }
        walk(tools, namespace, &winners, &affected, &descriptors)
    };
    let mut out = raw.to_vec();
    let tools = root.get("tools");
    if tools.is_array() {
        gj::set_raw(&mut out, "tools", normalize_tools(&tools, b""));
    }
    let input = root.get("input").array();
    let patch_history: HashSet<Vec<u8>> = input
        .iter()
        .filter(|item| {
            &*item.get("type").bytes() == b"custom_tool_call" && trim_space(&item.get("name").bytes()) == b"apply_patch"
        })
        .map(|item| str_of(&item.get("call_id")))
        .collect();
    for (i, item) in input.iter().enumerate() {
        let path = format!("input.{i}");
        match &*item.get("type").bytes() {
            b"additional_tools" => {
                let tools = item.get("tools");
                if tools.is_array() {
                    gj::set_raw(&mut out, &format!("{path}.tools"), normalize_tools(&tools, b""));
                }
            }
            b"custom_tool_call" => {
                if trim_space(&item.get("name").bytes()) != b"apply_patch" {
                    continue;
                }
                let patch = item.get("input");
                if patch.kind != Kind::String {
                    return Err("apply_patch history input must be a string".into());
                }
                gj::set_str(&mut out, &format!("{path}.type"), "function_call");
                gj::set_str(
                    &mut out,
                    &format!("{path}.arguments"),
                    apply_patch::wrap_input(&patch.s),
                );
                gj::delete(&mut out, &format!("{path}.input"));
            }
            b"custom_tool_call_output" if patch_history.contains(&*item.get("call_id").bytes()) => {
                gj::set_str(&mut out, &format!("{path}.type"), "function_call_output");
            }
            _ => {}
        }
    }
    fn normalize_choice(
        choice: &Res<'_>,
        winners: &HashMap<Vec<u8>, usize>,
        descriptors: &[responses_tools::Descriptor<'_>],
    ) -> Vec<u8> {
        let mut out = choice.raw.to_vec();
        let qualified = qualify_namespace_name(&choice.get("namespace").bytes(), &choice.get("name").bytes());
        if let Some(&winner) = winners.get(&qualified)
            && apply_patch::is_custom_tool(&descriptors[winner].tool)
            && &*choice.get("type").bytes() == b"custom"
        {
            gj::set_str(&mut out, "type", "function");
        }
        for (i, child) in choice.get("tools").array().iter().enumerate() {
            gj::set_raw(
                &mut out,
                &format!("tools.{i}"),
                normalize_choice(child, winners, descriptors),
            );
        }
        out
    }
    let choice = root.get("tool_choice");
    if choice.is_object() {
        gj::set_raw(
            &mut out,
            "tool_choice",
            normalize_choice(&choice, &winners, &descriptors),
        );
    }
    Ok(out)
}

/// helps NormalizeApplyPatchResponsesRequest: [`normalize_request`] after preferring the
/// Chat client's ordinary `apply_patch` functions over a custom one (when the executor
/// passes the client's original Chat request).
pub fn normalize_executor_request(body: &[u8], original: Option<&[u8]>) -> Result<Vec<u8>, String> {
    match original {
        Some(original) => normalize_request(&prefer_chat_function_patch_tools(original, body)),
        None => normalize_request(body),
    }
}

/// preferChatFunctionPatchTools: a Chat request that also declares an ordinary function
/// named like the custom patch tool keeps the function (the Chat converter's winner rule).
pub(super) fn prefer_chat_function_patch_tools(original: &[u8], declarations: &[u8]) -> Vec<u8> {
    let ordinary: HashSet<Vec<u8>> = gj::get(original, "tools")
        .array()
        .iter()
        .filter(|tool| &*tool.get("type").bytes() == b"function")
        .map(|tool| str_of(&tool.get("function.name")))
        .collect();
    if ordinary.is_empty() {
        return declarations.to_vec();
    }
    let declared = gj::get(declarations, "tools").array();
    let available: HashSet<Vec<u8>> = declared
        .iter()
        .filter(|tool| &*tool.get("type").bytes() == b"function")
        .map(|tool| str_of(&tool.get("name")))
        .collect();
    let tools: Vec<Vec<u8>> = declared
        .iter()
        .filter(|tool| {
            let name = str_of(&tool.get("name"));
            !(apply_patch::is_custom_tool(tool) && ordinary.contains(&name) && available.contains(&name))
        })
        .map(|tool| tool.raw.to_vec())
        .collect();
    let mut out = declarations.to_vec();
    gj::set_raw(&mut out, "tools", join_raw_array(&tools));
    out
}
