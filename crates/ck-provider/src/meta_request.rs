use super::*;
use crate::payload::rewrite_elements;

/// `SanitizeMetaWebSearchTools`: Meta rejects `search_content_types` on `web_search` tools,
/// top level or inside a namespace.
pub(crate) fn sanitize_web_search_tools(body: &mut Vec<u8>) {
    fn strip(tool: &gj::Res<'_>) -> Option<Vec<u8>> {
        if &*tool.get("type").bytes() != b"web_search" || !tool.get("search_content_types").exists() {
            return None;
        }
        gj::try_delete(tool.raw(), "search_content_types").ok()
    }
    let updated = rewrite_elements(&gj::get(body, "tools"), |tool| {
        if &*tool.get("type").bytes() != b"namespace" {
            return strip(tool);
        }
        let nested = rewrite_elements(&tool.get("tools"), strip)?;
        gj::try_set_raw(tool.raw(), "tools", nested).ok()
    });
    if let Some(tools) = updated {
        gj::set_raw(body, "tools", tools);
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_web_search_tools;

    #[test]
    fn web_search_content_types_leave_a_long_tool_list() {
        let body = |tool: &str| {
            let tools = vec![tool; 40_000].join(", ");
            format!(r#"{{"tools":[{tools}, {{"type":"namespace","tools":[{tools}]}}],"n":1}}"#)
        };
        let mut out = body(r#"{"type":"web_search","search_content_types":["text"],"x":1}"#).into_bytes();
        sanitize_web_search_tools(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), body(r#"{"type":"web_search","x":1}"#));
    }
}
