//! The buffered Interactions response as a Responses response.

use super::*;

/// The (status, incomplete reason) of an interaction's status and finish reason.
pub(super) fn incomplete_reason(status: &[u8], reason: &[u8]) -> Option<&'static str> {
    if reason == b"content_filter" {
        Some("content_filter")
    } else if status == b"incomplete" || reason == b"length" || reason == b"max_tokens" {
        Some("max_output_tokens")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------
// Interactions -> Responses (non-stream)

/// interactionsStepToResponsesOutput.
fn step_to_output(step: &Res<'_>, antigravity: bool, identities: &HashMap<Vec<u8>, Identity>) -> Option<Vec<u8>> {
    match step.get("type").bytes().as_ref() {
        b"model_output" => {
            let mut item = br#"{"type":"message","role":"assistant","content":[]}"#.to_vec();
            let id = first_nonblank(&[&step.get("id").bytes(), &step.get("step_id").bytes()]);
            if !id.is_empty() {
                gj::set_str(&mut item, "id", &id);
            }
            let content = step.get("content");
            let mut parts = vec![];
            if content.kind == Kind::String {
                let mut part = br#"{"type":"output_text","text":""}"#.to_vec();
                gj::set_str(&mut part, "text", content.bytes());
                parts.push(part);
            } else {
                content.each(|_, part| {
                    parts.extend(content_part_to_responses(&part, "assistant"));
                    true
                });
            }
            gj::set_items(&mut item, "content", &parts);
            Some(item)
        }
        b"thought" => {
            let mut item = br#"{"type":"reasoning","summary":[]}"#.to_vec();
            let signature = thought_signature(step);
            if !signature.is_empty() {
                gj::set_str(&mut item, "encrypted_content", &signature);
            }
            gj::set_items(
                &mut item,
                "summary",
                &summary_parts(&content_texts(&step.get("content"))),
            );
            Some(item)
        }
        b"function_call" => {
            let mut item = function_call_item(step, antigravity, identities);
            gj::set_str(&mut item, "status", "completed");
            Some(item)
        }
        _ => None,
    }
}

/// The client request whose tools define the identity map.
pub(super) fn identity_source<'a>(ctx: &ResponseCtx<'a>) -> &'a [u8] {
    if ctx.original_request.is_empty() {
        ctx.translated_request
    } else {
        ctx.original_request
    }
}

/// ConvertInteractionsResponseToOpenAIResponsesNonStream.
pub(crate) fn interactions_to_responses_non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let mut out = br#"{"id":"","object":"response","status":"completed","model":"","output":[]}"#.to_vec();
    gj::set_str(
        &mut out,
        "id",
        first_nonblank(&[&root.get("id").bytes(), &root.get("interaction.id").bytes()]),
    );
    let model = response_model(ctx.model, &root);
    gj::set_str(&mut out, "model", &model);
    let mut steps = root.get("steps");
    if !steps.exists() {
        steps = root.get("interaction.steps");
    }
    let antigravity = is_antigravity(&model);
    let source = identity_source(ctx);
    let identities = if source.is_empty() {
        HashMap::new()
    } else {
        tool_identity_map(source, antigravity)
    };
    let patch_enabled = identities.values().any(|i| i.apply_patch);
    let status = first_nonblank(&[&root.get("status").bytes(), &root.get("interaction.status").bytes()]);
    let source_error = first_existing(&root, &["error", "interaction.error"]);
    let mut failed =
        patch_enabled && (status == b"failed" || (source_error.exists() && source_error.kind != Kind::Null));
    let mut outputs = vec![];
    steps.each(|_, step| {
        if failed {
            return false;
        }
        let is_call = step.get("type").bytes().as_ref() == b"function_call";
        let name = step.get("name").bytes();
        if patch_enabled && is_call && name.is_empty() {
            failed = true;
            return false;
        }
        if is_call && identities.get(name.as_ref()).is_some_and(|i| i.apply_patch) {
            let arguments = json_string_value(&step.get("arguments"), b"{}");
            if !gj::valid(body) || CallState::default().finish_arguments(&arguments).is_err() {
                failed = true;
                return false;
            }
        }
        outputs.extend(step_to_output(&step, antigravity, &identities));
        true
    });
    if failed {
        return Err(Error(apply_patch::UPSTREAM_ERROR_MESSAGE.into()));
    }
    if !outputs.is_empty() {
        gj::set_raw(&mut out, "output", gj::join(&outputs));
    }
    let reason = first_nonblank(&[
        &root.get("finish_reason").bytes(),
        &root.get("interaction.finish_reason").bytes(),
    ]);
    if let Some(reason) = incomplete_reason(&status, &reason) {
        gj::set_str(&mut out, "status", "incomplete");
        gj::set_str(&mut out, "incomplete_details.reason", reason);
    }
    let environment = first_nonblank(&[
        &root.get("environment_id").bytes(),
        &root.get("interaction.environment_id").bytes(),
        &root.get("environment.id").bytes(),
        &root.get("interaction.environment.id").bytes(),
    ]);
    if !environment.is_empty() {
        gj::set_str(&mut out, "environment_id", &environment);
    }
    set_responses_usage(&mut out, "usage", &interactions_usage(&root));
    Ok(out)
}
