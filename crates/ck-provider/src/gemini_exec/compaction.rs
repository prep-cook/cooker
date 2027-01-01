use crate::json as gj;

const DISABLED_TOOLS: &[u8] = br#"{"functionCallingConfig":{"mode":"NONE"}}"#;

/// Only function declarations needed to interpret history go to a summary.
pub(super) fn disable_tools(body: &mut Vec<u8>) -> Option<Vec<u8>> {
    let tools = gj::get(body, "tools");
    if tools
        .array()
        .iter()
        .any(|group| group.get("functionDeclarations").is_array())
    {
        let declarations = tools.raw().to_vec();
        gj::set_raw(body, "toolConfig", DISABLED_TOOLS);
        Some(declarations)
    } else {
        gj::delete(body, "tools");
        None
    }
}

/// Rules can drop the tool list but cannot add tools or enable calling them.
pub(super) fn tools_disabled(body: &[u8], declarations: Option<&[u8]>) -> bool {
    let mut tools = false;
    let mut disabled = false;
    let mut safe = true;
    gj::parse(body).each(|key, value| {
        safe = match key.str().as_ref() {
            "tools" if value.is_array() && value.array().is_empty() => !tools,
            "tools" if value.kind != gj::Kind::Null => {
                let unchanged = !tools && declarations == Some(value.raw());
                tools = true;
                unchanged
            }
            "toolConfig" if value.kind != gj::Kind::Null => {
                let unchanged = !disabled && value.raw() == DISABLED_TOOLS;
                disabled = true;
                unchanged
            }
            "tool_config" | "tool_choice" | "toolChoice" | "additional_tools" | "additionalTools" => {
                value.kind == gj::Kind::Null
            }
            _ => true,
        };
        safe
    });
    safe && (!tools || disabled)
}
