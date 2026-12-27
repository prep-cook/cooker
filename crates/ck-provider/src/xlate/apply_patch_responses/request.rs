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

pub(super) fn str_of(r: &Res<'_>) -> Vec<u8> {
    r.bytes().into_owned()
}

// ---------------------------------------------------------------------------------------
// Request normalization

/// The declarations that decide what gets rewritten.
struct Declarations<'a> {
    all: Vec<responses_tools::Descriptor<'a>>,
    winners: HashMap<Vec<u8>, usize>,
    /// The names that have a custom patch declaration.
    affected: HashSet<Vec<u8>>,
}

/// `array` with each element `edit` answers replaced, spliced in one pass so the bytes
/// between elements stay; `None` when it replaces none.
fn edit_elements(
    array: &Res<'_>,
    mut edit: impl FnMut(&Res<'_>) -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Vec<u8>>, String> {
    let mut out = vec![];
    let mut copied = 0;
    for item in array.array() {
        let Some(new) = edit(&item)? else { continue };
        let start = item.index - array.index;
        out.extend_from_slice(&array.raw[copied..start]);
        out.extend_from_slice(&new);
        copied = start + item.raw.len();
    }
    if copied == 0 {
        return Ok(None);
    }
    out.extend_from_slice(&array.raw[copied..]);
    Ok(Some(out))
}

fn normalize_tools(tools: &Res<'_>, namespace: &[u8], declarations: &Declarations<'_>) -> Vec<u8> {
    let mut items = vec![];
    for tool in tools.array() {
        let mut item = tool.raw.to_vec();
        if &*tool.get("type").bytes() == b"namespace" {
            for key in ["tools", "children"] {
                let children = tool.get(key);
                if children.is_array() {
                    let normalized = normalize_tools(&children, &tool.get("name").bytes(), declarations);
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
            if let Some(&winner) = declarations.winners.get(&qualified)
                && declarations.affected.contains(&qualified)
            {
                if declarations.all[winner].tool.index != tool.index {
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
    gj::join(&items)
}

/// An `input` item rewritten, `None` when it stays. `patch_history` holds the call IDs of
/// the custom patch calls.
fn normalize_item(
    item: &Res<'_>,
    patch_history: &HashSet<Vec<u8>>,
    declarations: &Declarations<'_>,
) -> Result<Option<Vec<u8>>, String> {
    let mut out;
    match &*item.get("type").bytes() {
        b"additional_tools" => {
            let tools = item.get("tools");
            if declarations.affected.is_empty() || !tools.is_array() {
                return Ok(None);
            }
            out = item.raw.to_vec();
            gj::set_raw(&mut out, "tools", normalize_tools(&tools, b"", declarations));
        }
        b"custom_tool_call" if trim_space(&item.get("name").bytes()) == b"apply_patch" => {
            let patch = item.get("input");
            if patch.kind != Kind::String {
                return Err("apply_patch history input must be a string".into());
            }
            out = item.raw.to_vec();
            gj::set_str(&mut out, "type", "function_call");
            gj::set_str(&mut out, "arguments", apply_patch::wrap_input(&patch.s));
            gj::delete(&mut out, "input");
        }
        b"custom_tool_call_output" if patch_history.contains(&*item.get("call_id").bytes()) => {
            out = item.raw.to_vec();
            gj::set_str(&mut out, "type", "function_call_output");
        }
        _ => return Ok(None),
    }
    Ok(Some(out))
}

fn normalize_choice(choice: &Res<'_>, declarations: &Declarations<'_>) -> Result<Vec<u8>, String> {
    let mut out = choice.raw.to_vec();
    let qualified = qualify_namespace_name(&choice.get("namespace").bytes(), &choice.get("name").bytes());
    if let Some(&winner) = declarations.winners.get(&qualified)
        && apply_patch::is_custom_tool(&declarations.all[winner].tool)
        && &*choice.get("type").bytes() == b"custom"
    {
        gj::set_str(&mut out, "type", "function");
    }
    let children = edit_elements(&choice.get("tools"), |child| {
        let new = normalize_choice(child, declarations)?;
        Ok((new != *child.raw).then_some(new))
    })?;
    if let Some(children) = children {
        gj::set_raw(&mut out, "tools", children);
    }
    Ok(out)
}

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
    let all = responses_tools::descriptors(&root);
    let winners = responses_tools::winners(&all);
    let affected = all
        .iter()
        .filter(|d| apply_patch::is_custom_tool(&d.tool))
        .map(|d| d.name.clone())
        .collect();
    let declarations = Declarations { all, winners, affected };
    let mut out = raw.to_vec();
    let tools = root.get("tools");
    if !declarations.affected.is_empty() && tools.is_array() {
        gj::set_raw(&mut out, "tools", normalize_tools(&tools, b"", &declarations));
    }
    let input = root.get("input");
    let patch_history: HashSet<Vec<u8>> = input
        .array()
        .iter()
        .filter(|item| {
            &*item.get("type").bytes() == b"custom_tool_call" && trim_space(&item.get("name").bytes()) == b"apply_patch"
        })
        .map(|item| str_of(&item.get("call_id")))
        .collect();
    if let Some(input) = edit_elements(&input, |item| normalize_item(item, &patch_history, &declarations))? {
        gj::set_raw(&mut out, "input", input);
    }
    let choice = root.get("tool_choice");
    if choice.is_object() {
        gj::set_raw(&mut out, "tool_choice", normalize_choice(&choice, &declarations)?);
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
    gj::set_raw(&mut out, "tools", gj::join(&tools));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_history_without_a_declaration_leaves_unrelated_tools_unchanged() {
        let raw = br#"{"tools":[ {"type":"function","name":"lookup"} ],"input":[{"type":"additional_tools","tools":[ {"type":"function","name":"other"} ]},{"type":"custom_tool_call","name":"apply_patch","call_id":"p","input":"patch"},{"type":"custom_tool_call_output","call_id":"p","output":"ok"}]}"#;
        let out = normalize_request(raw).unwrap();
        for path in ["tools", "input.0.tools"] {
            assert_eq!(gj::get(&out, path).raw, gj::get(raw, path).raw);
        }
        assert_eq!(gj::get(&out, "input.1.type").str(), "function_call");
        assert_eq!(gj::get(&out, "input.2.type").str(), "function_call_output");
    }

    #[test]
    fn long_patch_histories_and_choices_are_rewritten() {
        const ITEMS: usize = 10_000;
        let call = format!(
            r#"{{"type":"custom_tool_call","call_id":"c","name":"apply_patch","input":"{}"}}"#,
            "x".repeat(500)
        );
        let choice = r#"{"type":"custom","name":"apply_patch"}"#;
        let raw = format!(
            r#"{{"tools":[{{"type":"custom","name":"apply_patch"}}],"input":[{}],"tool_choice":{{"type":"allowed_tools","tools":[{}]}}}}"#,
            vec![call.as_str(); ITEMS].join(" , "),
            vec![choice; ITEMS].join(" , ")
        );
        let out = normalize_request(raw.as_bytes()).unwrap();
        let input = gj::get(&out, "input").array();
        assert_eq!(input.len(), ITEMS);
        assert_eq!(input[ITEMS - 1].get("type").str(), "function_call");
        assert!(!input[ITEMS - 1].get("input").exists());
        let choices = gj::get(&out, "tool_choice.tools").array();
        assert_eq!(choices.len(), ITEMS);
        assert_eq!(choices[ITEMS - 1].get("type").str(), "function");
        // The space between the elements stays as sent.
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches("} , {").count(), 2 * (ITEMS - 1));
    }
}
