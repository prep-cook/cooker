//! The buffered Codex response as a Chat completion.

use super::*;

/// ConvertCodexResponseToOpenAINonStream: a terminal Codex event as one chat completion.
pub fn non_stream(ctx: &ResponseCtx<'_>, raw: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(raw);
    let kind = root.get("type").bytes();
    if kind.as_ref() != b"response.completed" && kind.as_ref() != b"response.incomplete" {
        return Ok(vec![]);
    }
    let response = root.get("response");
    let mut t = br#"{"id":"","object":"chat.completion","created":123456,"model":"model","choices":[{"index":0,"message":{"role":"assistant","content":null,"reasoning_content":null,"tool_calls":null},"finish_reason":null,"native_finish_reason":null}]}"#.to_vec();
    let mut tier = response_tier(&response);
    if tier.is_empty() {
        tier = response_tier(&root);
    }
    if !tier.is_empty() {
        gj::set_str(&mut t, "service_tier", tier);
    }
    let model = response.get("model");
    if model.exists() {
        gj::set_str(&mut t, "model", model.bytes());
    }
    let created = response.get("created_at");
    gj::set_int(
        &mut t,
        "created",
        if created.exists() { created.int() } else { now_unix() },
    );
    let id = response.get("id");
    if id.exists() {
        gj::set_str(&mut t, "id", id.bytes());
    }
    set_usage(&mut t, &response.get("usage"));

    let mut calls: Vec<Vec<u8>> = vec![];
    let x_search = has_x_search(ctx.translated_request);
    let output = response.get("output");
    if output.is_array() {
        let (mut text, mut reasoning) = (vec![], vec![]);
        let mut images = vec![];
        let (mut annotations, mut annotation_keys, mut text_runes) = (vec![], HashSet::new(), 0i64);
        for item in output.array() {
            match item.get("type").bytes().as_ref() {
                b"reasoning" => {
                    let summary = item.get("summary");
                    if summary.is_array()
                        && let Some(first) = summary
                            .array()
                            .into_iter()
                            .find(|s| s.get("type").bytes().as_ref() == b"summary_text")
                    {
                        reasoning.extend_from_slice(&first.get("text").bytes());
                    }
                    let content = item.get("content");
                    if content.is_array() {
                        for c in content.array() {
                            if c.get("type").bytes().as_ref() == b"reasoning_text" {
                                reasoning.extend_from_slice(&c.get("text").bytes());
                            }
                        }
                    }
                }
                b"message" => {
                    // Every output_text part, with its URL citations (16d98881).
                    let content = item.get("content");
                    if content.is_array() {
                        for part in content.array() {
                            if part.get("type").bytes().as_ref() != b"output_text" {
                                continue;
                            }
                            let part_text = part.get("text").bytes();
                            text.extend_from_slice(&part_text);
                            annotations.extend(url_citations(
                                &annotation_results(part.get("annotations")),
                                text_runes,
                                &mut annotation_keys,
                            ));
                            text_runes += go_runes(&part_text).count() as i64;
                        }
                    }
                }
                b"function_call" | b"custom_tool_call" => {
                    if x_search && x_search_call(&item, ctx.original_request) {
                        continue;
                    }
                    let mut call = br#"{"id":"","type":"function","function":{"name":"","arguments":""}}"#.to_vec();
                    let call_id = item.get("call_id");
                    if call_id.exists() {
                        gj::set_str(&mut call, "id", call_id.bytes());
                    }
                    let name = item.get("name");
                    if name.exists() {
                        gj::set_str(
                            &mut call,
                            "function.name",
                            restore_name(ctx.original_request, name.bytes().into_owned()),
                        );
                    }
                    let mut args = tool_arguments(&item);
                    if is_custom_patch(ctx.original_request, &item) {
                        args = apply_patch::wrap_input(&args);
                    }
                    gj::set_str(&mut call, "function.arguments", args);
                    calls.push(call);
                }
                b"image_generation_call" => {
                    let b64 = item.get("result").bytes();
                    if !b64.is_empty() {
                        let url = [
                            &b"data:"[..],
                            &image_mime(&item.get("output_format").bytes()),
                            b";base64,",
                            &b64,
                        ]
                        .concat();
                        images.push(image_payload(images.len(), &url));
                    }
                }
                _ => {}
            }
        }
        if !text.is_empty() {
            gj::set_str(&mut t, "choices.0.message.content", text);
        }
        if !reasoning.is_empty() {
            gj::set_str(&mut t, "choices.0.message.reasoning_content", reasoning);
        }
        if !annotations.is_empty() {
            gj::set_raw(&mut t, "choices.0.message.annotations", gj::join(&annotations));
        }
        if !calls.is_empty() {
            gj::set_raw(&mut t, "choices.0.message.tool_calls", gj::join(&calls));
        }
        if !images.is_empty() {
            gj::set_raw(&mut t, "choices.0.message.images", gj::join(&images));
        }
    }
    let status = response.get("status");
    if status.exists() {
        let (finish, native): (Vec<u8>, Vec<u8>) = match status.bytes().as_ref() {
            b"completed" if !calls.is_empty() => (b"tool_calls".to_vec(), b"tool_calls".to_vec()),
            b"completed" => (b"stop".to_vec(), b"stop".to_vec()),
            b"incomplete" => {
                let native = response.get("incomplete_details.reason").bytes().into_owned();
                let finish = match native.as_slice() {
                    b"max_tokens" | b"max_output_tokens" => b"length".to_vec(),
                    b"content_filter" => b"content_filter".to_vec(),
                    _ => b"stop".to_vec(),
                };
                (finish, native)
            }
            _ => (vec![], vec![]),
        };
        if !finish.is_empty() {
            gj::set_str(&mut t, "choices.0.finish_reason", finish);
            gj::set_str(&mut t, "choices.0.native_finish_reason", native);
        }
    }
    Ok(t)
}
