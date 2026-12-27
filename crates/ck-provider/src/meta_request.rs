use super::*;
use crate::payload::rewrite_elements;
pub(super) struct Prepared {
    pub(super) body: Vec<u8>,
    /// Transforms for the client's response format against the Codex upstream.
    pub(super) response: &'static Pair,
    /// Go's `ApplyPatchResponsesState` for this request.
    pub(super) apply_patch: apply_patch_responses::State,
}

fn not_registered(what: &str) -> ExecError {
    ExecError::local(
        501,
        FailureScope::Request,
        format!("{what} translation pair is not registered"),
    )
}

/// Prepare Meta controls before the shared apply_patch bridge and payload rules.
pub(super) fn prepare(req: &ExecRequest, cfg: &Config, stream: bool) -> Result<Prepared, ExecError> {
    let Some(response) = crate::xlate::pair(req.response_format, Format::Codex) else {
        return Err(not_registered("Meta response"));
    };
    let has_request_transformer = crate::xlate::pair(req.source_format, Format::Codex).is_some();
    if !has_request_transformer {
        return Err(not_registered("Meta request"));
    }
    let base_model = parse_suffix(&req.model).model_name;
    let is_compat = req.resolved_model.as_ref().is_some_and(|r| r.is_compat());
    let settings = crate::wire_codex_client::Settings::from_config(cfg);
    let translate = |body: &[u8]| {
        let mut body = crate::payload::normalize_codex_tool_integer_types(body, &req.headers);
        if req.source_format == Format::OpenAIResponse
            && let Some(next) = crate::wire_codex_client::rewrite_orphan_delegation_input(
                &req.headers,
                &body,
                settings.orphan_delegation,
            )
        {
            body = next;
        }
        crate::xlate::meta::translate_request(
            req.source_format,
            &RequestCtx {
                model: &base_model,
                stream,
                tool_search: false,
            },
            &body,
            is_compat,
        )
        .map_err(|e| ExecError::local(400, FailureScope::Request, e.0))
    };
    // Go translates the original request first, for payload-rule defaults, then the
    // working one, even when they are equal.
    let original_translated = translate(original(req));
    let mut body = translate(&req.body)?;
    let original_translated = crate::translate::baseline_or_working(original_translated, &body);
    // Go `cliproxyauth.ResolvedModelInfo`: capabilities bound to this attempt.
    let caps = req.resolved_model.as_ref().map(|r| ModelCaps::from(&r.info));
    let thinking = apply_request_thinking(
        &RequestThinking {
            payload: Some(&req.body[..]),
            original: Some(&original(req)[..]),
            model: &req.model,
            from: req.source_format.as_str(),
            to: "codex",
            provider: PROVIDER,
            resolved: caps.as_ref().map(Some),
            has_request_transformer,
            updates_changed: false,
        },
        body,
    )
    .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))?;
    body = thinking;
    set_string_if_different(&mut body, "model", &base_model);
    set_bool_if_different(&mut body, "stream", stream);
    for key in ["generate", "stream_options", "client_metadata"] {
        gj::delete(&mut body, key);
    }
    let apply_patch = apply_patch_responses::State::new(req.source_format, original(req), &original_translated);
    body = apply_patch_responses::normalize_executor_request(&body, Some(original(req)))
        .map_err(|e| ExecError::local(500, FailureScope::Request, e))?;
    normalize_codex_instructions(&mut body);
    body = sanitize_reasoning_encrypted_content(body);
    sanitize_web_search_tools(&mut body);
    body = crate::payload::normalize_codex_tool_integer_types(&body, &req.headers);
    // The payload rules are the last change to the body (868e137).
    body = payload_rules(cfg, req, &base_model, PROVIDER, body, &original_translated)?;
    Ok(Prepared {
        body,
        response,
        apply_patch,
    })
}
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
