//! The native web-search request.

use super::*;

// ---------------------------------------------------------------------------------------
// Native web search (web_search.go)

/// isClaudeTypedWebSearchToolType.
pub(crate) fn is_typed_web_search(kind: &[u8]) -> bool {
    kind == b"web_search_20250305" || kind == b"web_search_20260209"
}

/// hasClaudeTypedWebSearchTool.
pub(crate) fn has_typed_web_search_tool(raw: &[u8]) -> bool {
    let tools = gj::get(raw, "tools");
    tools.is_array()
        && tools
            .array()
            .iter()
            .any(|t| is_typed_web_search(&t.get("type").bytes()))
}

/// shouldBuildAntigravityWebSearchRequest.
pub(super) fn should_build_web_search(model: &str, raw: &[u8]) -> bool {
    let tools = gj::get(raw, "tools");
    let only_search = tools.is_array() && {
        let tools = tools.array();
        !tools.is_empty() && tools.iter().all(|t| is_typed_web_search(&t.get("type").bytes()))
    };
    let choice = gj::get(raw, "tool_choice");
    let allowed = if !choice.exists() {
        true
    } else if choice.kind == Kind::String {
        matches!(choice.s.as_ref(), b"" | b"auto" | b"any")
    } else if choice.is_object() {
        match choice.get("type").bytes().as_ref() {
            b"" | b"auto" | b"any" => true,
            b"tool" => choice.get("name").bytes().as_ref() == b"web_search",
            _ => false,
        }
    } else {
        false
    };
    crate::xlate::gemini_web_search::antigravity_web_search(model) && only_search && allowed
}

/// buildAntigravityWebSearchRequest.
pub(crate) fn web_search_request(model: &str, raw: &[u8]) -> Vec<u8> {
    let tools = gj::get(raw, "tools").array();
    let search_tool = tools.iter().find(|t| is_typed_web_search(&t.get("type").bytes()));
    let max_results = search_tool
        .map(|t| t.get("max_uses").int())
        .filter(|&n| n > 0)
        .unwrap_or(5);
    let domains: Vec<Vec<u8>> = search_tool
        .map(|t| t.get("allowed_domains"))
        .filter(Res::is_array)
        .map(|d| {
            d.array()
                .iter()
                .filter(|d| d.kind == Kind::String)
                .map(|d| trim_space(&d.s).to_vec())
                .filter(|d| !d.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut out = br#"{"model":"","requestType":"web_search","request":{"contents":[{"role":"user","parts":[{"text":""}]}],"systemInstruction":{"role":"user","parts":[{"text":""}]},"tools":[{"googleSearch":{"enhancedContent":{"imageSearch":{"maxResultCount":5}}}}],"generationConfig":{"candidateCount":1}}}"#.to_vec();
    gj::set_str(&mut out, "model", model);
    gj::set_str(&mut out, "request.contents.0.parts.0.text", web_search_query(raw));
    gj::set_str(
        &mut out,
        "request.systemInstruction.parts.0.text",
        WEB_SEARCH_INSTRUCTION,
    );
    gj::set_int(
        &mut out,
        "request.tools.0.googleSearch.enhancedContent.imageSearch.maxResultCount",
        max_results,
    );
    if !domains.is_empty() {
        gj::set_raw(
            &mut out,
            "request.tools.0.googleSearch.includedDomains",
            gj::quote_all(&domains),
        );
    }
    set_stop_sequence_array(&mut out, &gj::get(raw, "stop_sequences"));
    if provider(model) == Provider::Gemini {
        set_response_schema(&mut out, raw);
    }
    out
}

/// extractClaudeWebSearchQuery: the text of the last user (or role-less) message with any.
fn web_search_query(raw: &[u8]) -> Vec<u8> {
    let messages = gj::get(raw, "messages");
    if !messages.is_array() {
        return vec![];
    }
    for message in messages.array().iter().rev() {
        let role = message.get("role").bytes();
        if !role.is_empty() && role.as_ref() != b"user" {
            continue;
        }
        let content = message.get("content");
        let query = if content.kind == Kind::String {
            trim_space(&content.s).to_vec()
        } else if content.is_array() {
            let texts: Vec<Vec<u8>> = content
                .array()
                .iter()
                .map(|p| trim_space(&p.get("text").bytes()).to_vec())
                .filter(|t| !t.is_empty())
                .collect();
            trim_space(&texts.join(&b'\n')).to_vec()
        } else {
            vec![]
        };
        if !query.is_empty() {
            return query;
        }
    }
    vec![]
}
