//! The buffered Chat completion as a Responses response.

use super::*;

/// ConvertOpenAIChatCompletionsResponseToOpenAIResponsesNonStream.
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let index = ToolIndex::from_raw(pick_request(ctx.original_request, ctx.translated_request));
    let request = ctx.translated_request;
    let finish = root.get("choices.0.finish_reason").bytes().into_owned();
    let incomplete = incomplete_details(&finish);

    let mut resp = br#"{"id":"","object":"response","created_at":0,"status":"completed","background":false,"error":null,"incomplete_details":null}"#.to_vec();
    gj::set_str(&mut resp, "status", status(&finish));
    if let Some(details) = incomplete {
        gj::set_raw(&mut resp, "incomplete_details", details);
    }
    let mut id = root.get("id").bytes().into_owned();
    if id.is_empty() {
        id = format!(
            "resp_{:x}_{}",
            now_nanos(),
            RESPONSE_IDS.fetch_add(1, Ordering::Relaxed) + 1
        )
        .into_bytes();
    }
    gj::set_str(&mut resp, "id", &id);
    let mut created = root.get("created").int();
    if created == 0 {
        created = now_unix();
    }
    gj::set_int(&mut resp, "created_at", created);
    let model = root.get("model");
    let model = model.exists().then(|| model.bytes().into_owned());
    if !request.is_empty() {
        copy_request_fields(
            &mut resp,
            request,
            "",
            Echo {
                model: model.as_deref(),
                max_tokens: true,
            },
        );
    } else if let Some(model) = &model {
        gj::set_str(&mut resp, "model", model);
    }

    let mut outputs: Vec<Vec<u8>> = vec![];
    let mut rc = gj::get(body, "choices.0.message.reasoning_content");
    if !rc.exists() || rc.bytes().is_empty() {
        rc = gj::get(body, "choices.0.message.reasoning");
    }
    let rc_text = rc.bytes().into_owned();
    let include_reasoning = !rc_text.is_empty() || (!request.is_empty() && gj::get(request, "reasoning").exists());
    if include_reasoning {
        let rid = id.strip_prefix(b"resp_").unwrap_or(&id);
        let mut item = br#"{"id":"","type":"reasoning","encrypted_content":"","summary":[]}"#.to_vec();
        gj::set_str(&mut item, "id", with_prefix(b"rs_", rid));
        if !rc_text.is_empty() {
            gj::set_str(&mut item, "summary.0.type", "summary_text");
            gj::set_str(&mut item, "summary.0.text", &rc_text);
        }
        outputs.push(item);
    }

    let item_status = status(&finish);
    let id_text = String::from_utf8_lossy(&id).into_owned();
    let mut failed = false;
    for choice in root.get("choices").array() {
        let message = choice.get("message");
        if !message.exists() {
            continue;
        }
        let choice_index = choice.get("index").int();
        let content = message.get("content");
        if content.exists() && !content.bytes().is_empty() {
            let mut item = br#"{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}"#.to_vec();
            gj::set_str(&mut item, "id", format!("msg_{id_text}_{choice_index}"));
            gj::set_str(&mut item, "status", item_status);
            gj::set_str(&mut item, "content.0.text", content.bytes());
            outputs.push(item);
        }
        let calls = message.get("tool_calls");
        if !calls.is_array() {
            continue;
        }
        for (tool_index, call) in calls.array().iter().enumerate() {
            let mut call_id = call.get("id").bytes().into_owned();
            if call_id.is_empty() {
                call_id = format!("call_{id_text}_{choice_index}_{tool_index}").into_bytes();
            }
            let name = index.canonical_name(&call.get("function.name").bytes());
            let args = call.get("function.arguments").bytes().into_owned();
            let mut item;
            if index.custom.contains(&name) {
                item = br#"{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}"#
                    .to_vec();
                gj::set_str(&mut item, "id", with_prefix(b"ctc_", &call_id));
                gj::set_str(&mut item, "status", item_status);
                let input = if index.is_apply_patch(&name) {
                    match CallState::default().finish_arguments(&args) {
                        Ok((_, full)) => full.into_bytes(),
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                } else {
                    unwrap_custom_tool_input(&args)
                };
                gj::set_str(&mut item, "input", &input);
            } else {
                item =
                    br#"{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}"#
                        .to_vec();
                gj::set_str(&mut item, "id", with_prefix(b"fc_", &call_id));
                gj::set_str(&mut item, "status", item_status);
                gj::set_str_no_html(&mut item, "arguments", &args);
            }
            gj::set_str(&mut item, "call_id", &call_id);
            index.apply_identity(&mut item, &name, "");
            outputs.push(item);
        }
        if failed {
            break;
        }
    }
    if failed {
        return Err(Error(apply_patch::UPSTREAM_ERROR_MESSAGE.into()));
    }
    if !outputs.is_empty() {
        gj::set_raw(&mut resp, "output", gj::join(&outputs));
    }
    let usage = root.get("usage");
    if usage.exists() {
        if ["prompt_tokens", "completion_tokens", "total_tokens"]
            .iter()
            .any(|k| usage.get(*k).exists())
        {
            gj::set_int(&mut resp, "usage.input_tokens", usage.get("prompt_tokens").int());
            let cached = usage.get("prompt_tokens_details.cached_tokens");
            if cached.exists() {
                gj::set_int(&mut resp, "usage.input_tokens_details.cached_tokens", cached.int());
            }
            gj::set_int(&mut resp, "usage.output_tokens", usage.get("completion_tokens").int());
            let reasoning = usage.get("output_tokens_details.reasoning_tokens");
            if reasoning.exists() {
                gj::set_int(
                    &mut resp,
                    "usage.output_tokens_details.reasoning_tokens",
                    reasoning.int(),
                );
            }
            gj::set_int(&mut resp, "usage.total_tokens", usage.get("total_tokens").int());
        } else {
            AnyValue::from_res(&usage).set(&mut resp, "usage");
        }
    }
    Ok(resp)
}
