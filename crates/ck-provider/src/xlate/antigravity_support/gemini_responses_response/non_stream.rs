//! The non-streaming response.

use super::*;

enum Output {
    Reasoning(usize),
    Message(usize),
    Function(usize),
    Detached(usize),
}

#[allow(unused_assignments)]
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = unwrap_response_root(gj::parse(body));
    let request = pick_request(ctx.original_request, ctx.translated_request);
    let sanitized = sanitized_tool_name_map(ctx.original_request);
    let identities = reverse_identity_map(request);

    let mut resp =
        br#"{"id":"","object":"response","created_at":0,"status":"completed","background":false,"error":null,"incomplete_details":null}"#
            .to_vec();
    let (_, status, incomplete_details) = terminal_state(&root.get("candidates.0.finishReason").bytes());
    gj::set_str(&mut resp, "status", status);
    if let Some(details) = incomplete_details {
        gj::set_raw(&mut resp, "incomplete_details", details);
    }
    let mut id = root.get("responseId").bytes().into_owned();
    if id.is_empty() {
        id = format!(
            "resp_{:x}_{}",
            now_nanos(),
            RESPONSE_IDS.fetch_add(1, Ordering::Relaxed) + 1
        )
        .into_bytes();
    }
    if !id.starts_with(b"resp_") {
        id = [&b"resp_"[..], &id].concat();
    }
    gj::set_str(&mut resp, "id", &id);
    let mut created_at = now_unix();
    let create_time = root.get("createTime");
    if create_time.exists()
        && let Some(t) = parse_rfc3339_unix(&create_time.bytes())
    {
        created_at = t;
    }
    gj::set_int(&mut resp, "created_at", created_at);
    let model_version = root.get("modelVersion");
    let model_version = model_version.exists().then(|| model_version.bytes().into_owned());
    if !request.is_empty() {
        let req = unwrap_request_root(gj::parse(request));
        copy_request_fields(
            &mut resp,
            &req.raw,
            "",
            Echo {
                model: model_version.as_deref(),
                ..Echo::default()
            },
        );
    } else if let Some(version) = &model_version {
        gj::set_str(&mut resp, "model", version);
    }
    let rid = id.strip_prefix(b"resp_").unwrap_or(&id).to_vec();

    // (text, signature, direction, target)
    let mut reasoning_outputs: Vec<(Vec<u8>, Vec<u8>, &str, &str)> = vec![];
    let mut function_outputs: Vec<(Vec<u8>, Vec<u8>)> = vec![];
    let mut message_outputs: Vec<(Vec<u8>, Vec<Vec<u8>>)> = vec![];
    let mut detached_outputs: Vec<(Vec<u8>, &str, &str)> = vec![];
    let mut order: Vec<Output> = vec![];
    let mut reasoning_signatures: HashSet<Vec<u8>> = HashSet::new();
    let (mut reasoning_text, mut reasoning_enc) = (Vec::new(), Vec::new());
    let (mut reasoning_direction, mut reasoning_target) = ("", "");
    let mut message_text: Vec<u8> = vec![];
    let mut message_signatures: Vec<Vec<u8>> = vec![];
    let mut part_mappings: Vec<PartMapping> = vec![];
    let mut rune_offset = 0i64;
    let mut tool_error: Option<String> = None;
    let mut evidence = EvidenceLog::default();
    let valid = gj::valid(body);

    macro_rules! flush_reasoning {
        () => {
            if !reasoning_text.is_empty() || !reasoning_enc.is_empty() {
                order.push(Output::Reasoning(reasoning_outputs.len()));
                if !reasoning_enc.is_empty() {
                    reasoning_signatures.insert(reasoning_enc.clone());
                }
                reasoning_outputs.push((
                    std::mem::take(&mut reasoning_text),
                    std::mem::take(&mut reasoning_enc),
                    reasoning_direction,
                    reasoning_target,
                ));
                (reasoning_direction, reasoning_target) = ("", "");
            }
        };
    }
    macro_rules! flush_message {
        () => {
            if !message_text.is_empty() {
                order.push(Output::Message(message_outputs.len()));
                message_outputs.push((
                    std::mem::take(&mut message_text),
                    std::mem::take(&mut message_signatures),
                ));
                rune_offset = 0;
            }
        };
    }
    macro_rules! detached {
        ($signature:expr, $direction:expr, $target:expr) => {
            order.push(Output::Detached(detached_outputs.len()));
            detached_outputs.push(($signature, $direction, $target));
        };
    }

    let parts = root.get("candidates.0.content.parts");
    if parts.is_array() {
        for (key, p) in parts.array().iter().enumerate() {
            let explicit = [p.get("partIndex"), p.get("index")].into_iter().find(Res::exists);
            let part_index = explicit.as_ref().map_or(key as i64, Res::int);
            let mut signature = upstream_signature(ctx.model, &p.get("thoughtSignature").bytes());
            if signature.is_empty() {
                signature = upstream_signature(ctx.model, &p.get("thought_signature").bytes());
            }
            if p.get("thought").bool() {
                flush_message!();
                rune_offset = 0;
                if !signature.is_empty() && !reasoning_enc.is_empty() && signature != reasoning_enc {
                    flush_reasoning!();
                }
                let text = p.get("text");
                if text.exists() {
                    reasoning_text.extend_from_slice(&text.bytes());
                }
                if !signature.is_empty() {
                    reasoning_enc = signature;
                    (reasoning_direction, reasoning_target) = (STANDALONE, TEXT);
                }
                continue;
            }
            let text = p.get("text").bytes().into_owned();
            if p.get("text").exists() && !text.is_empty() {
                let mut message_signature = vec![];
                if !signature.is_empty() {
                    if !reasoning_text.is_empty() && reasoning_enc.is_empty() {
                        reasoning_enc = signature;
                        (reasoning_direction, reasoning_target) = (NEXT, TEXT);
                    } else {
                        message_signature = signature;
                    }
                }
                flush_reasoning!();
                if message_signatures
                    .last()
                    .is_some_and(|last| message_signature.is_empty() || *last != message_signature)
                {
                    flush_message!();
                    rune_offset = 0;
                }
                part_mappings.push(PartMapping {
                    part_index,
                    message_index: message_outputs.len() as i64,
                    start_rune: rune_offset,
                    text: text.clone(),
                });
                rune_offset += rune_count(&text);
                message_text.extend_from_slice(&text);
                if !message_signature.is_empty() && message_signatures.last() != Some(&message_signature) {
                    message_signatures.push(message_signature);
                }
                continue;
            }
            let fc = p.get("functionCall");
            if fc.exists() {
                if !reasoning_text.is_empty() && reasoning_enc.is_empty() && !signature.is_empty() {
                    reasoning_enc = std::mem::take(&mut signature);
                    (reasoning_direction, reasoning_target) = (NEXT, FUNCTION);
                }
                flush_reasoning!();
                flush_message!();
                rune_offset = 0;
                let explicit_index = explicit.as_ref().map_or(-1, Res::int);
                let evidence_index = evidence.record(&identities, &fc, explicit_index, valid);
                let ev = &evidence.items[evidence_index];
                if ev.apply_patch
                    && let Some(err) = ev.err.clone()
                {
                    tool_error = Some(err);
                    break;
                }
                if ev.raw_name.is_empty() {
                    continue;
                }
                let raw_name = if ev.apply_patch {
                    ev.raw_name.clone()
                } else {
                    fc.get("name").bytes().into_owned()
                };
                let identity = resolve_identity(&identities, sanitized.as_ref(), &raw_name);
                if identity.apply_patch
                    && let Some(patch) = evidence.items[evidence_index].patch_call.as_mut()
                {
                    if let Err(err) = patch.finish_arguments(&fc.get("args").raw) {
                        tool_error = Some(err);
                        break;
                    }
                    continue;
                }
                let args = fc.get("args");
                let args = if args.exists() { args.raw.to_vec() } else { vec![] };
                let upstream_id = evidence.items[evidence_index].upstream_id.clone();
                let call_id = if (identity.apply_patch || identity.tool_search) && !upstream_id.is_empty() {
                    upstream_id
                } else {
                    format!(
                        "call_{:x}_{}",
                        now_nanos(),
                        FUNCTION_CALL_IDS.fetch_add(1, Ordering::Relaxed) + 1
                    )
                    .into_bytes()
                };
                let item = if identity.tool_search {
                    tool_search_call_item(&call_id, status, &args)
                } else if identity.custom {
                    let mut input = unwrap_custom_tool_input(&args);
                    if identity.apply_patch {
                        let mut patch = CallState::default();
                        let mut result = patch.finish_arguments(&args);
                        if !valid {
                            result = Err("invalid Gemini apply_patch response JSON".into());
                        }
                        match result {
                            Err(err) => {
                                tool_error = Some(err);
                                break;
                            }
                            Ok((_, decoded)) => input = decoded.into_bytes(),
                        }
                        evidence.items[evidence_index].patch_call = Some(patch);
                    }
                    let mut item = br#"{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}"#.to_vec();
                    gj::set_str(&mut item, "id", [&b"ctc_"[..], &call_id].concat());
                    gj::set_str(&mut item, "call_id", &call_id);
                    gj::set_str(&mut item, "input", &input);
                    set_identity(&mut item, &identity.name, &identity.namespace, "");
                    item
                } else {
                    let mut item = br#"{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}"#.to_vec();
                    gj::set_str(&mut item, "id", [&b"fc_"[..], &call_id].concat());
                    gj::set_str(&mut item, "call_id", &call_id);
                    gj::set_str_no_html(&mut item, "arguments", &args);
                    set_identity(&mut item, &identity.name, &identity.namespace, "");
                    item
                };
                order.push(Output::Function(function_outputs.len()));
                function_outputs.push((item, signature));
                continue;
            }
            if !signature.is_empty() {
                if !reasoning_text.is_empty() {
                    if reasoning_enc.is_empty() {
                        reasoning_enc = signature;
                        (reasoning_direction, reasoning_target) = (STANDALONE, TEXT);
                    } else if reasoning_enc != signature {
                        flush_reasoning!();
                        detached!(signature, PREVIOUS, TEXT);
                    }
                } else if !message_text.is_empty() {
                    if message_signatures.is_empty() {
                        message_signatures.push(signature);
                    } else if message_signatures.last() != Some(&signature) {
                        flush_message!();
                        rune_offset = 0;
                        detached!(signature, PREVIOUS, TEXT);
                    }
                } else if !function_outputs.is_empty() {
                    detached!(signature, PREVIOUS, FUNCTION);
                } else {
                    detached!(signature, NEXT, ANY);
                }
            }
        }
    }

    if tool_error.is_none() {
        tool_error = evidence.pending_identity_error(&identities);
    }
    if tool_error.is_some() {
        return Err(Error(apply_patch::UPSTREAM_ERROR_MESSAGE.into()));
    }
    let active_message = (!message_text.is_empty()).then_some(message_outputs.len());
    flush_reasoning!();
    flush_message!();

    let gm = ws::grounding_metadata(&root);
    let has_grounding = ws::has_valid_web_grounding(&gm);
    let mut ws_item = vec![];
    let mut citations: HashMap<i64, Vec<Vec<u8>>> = HashMap::new();
    if has_grounding {
        let queries = ws::grounding_queries(&gm);
        let mut query = queries.first().cloned().unwrap_or_default();
        if query.is_empty() && !request.is_empty() {
            query = ws::extract_query(&unwrap_request_root(gj::parse(request)));
        }
        let sources = ws::grounding_sources(&gm);
        ws_item = ws::web_search_call_item(&[&b"ws_"[..], &rid].concat(), &query, &queries, &sources);
        let texts: Vec<Vec<u8>> = message_outputs.iter().map(|m| m.0.clone()).collect();
        citations = ws::url_citations(&gm, &part_mappings, &texts).unwrap_or_default();
    }

    let mut outputs: Vec<Vec<u8>> = vec![];
    let mut seen_detached: HashSet<Vec<u8>> = HashSet::new();
    let mut detached_index = 0;
    let mut append_detached = |outputs: &mut Vec<Vec<u8>>, signature: &[u8], direction: &str, target: &str| {
        if signature.is_empty() || !seen_detached.insert(signature.to_vec()) {
            return;
        }
        let placement = if direction == PREVIOUS { "after" } else { "before" };
        let mut item = br#"{"id":"","type":"reasoning","encrypted_content":"","summary":[]}"#.to_vec();
        gj::set_str(
            &mut item,
            "id",
            [
                b"rs_",
                &rid[..],
                format!("_detached_{placement}_{detached_index}").as_bytes(),
            ]
            .concat(),
        );
        gj::set_str(
            &mut item,
            "encrypted_content",
            encrypted_content(ctx.model, signature, direction, target),
        );
        detached_index += 1;
        outputs.push(item);
    };
    let mut ws_appended = false;
    for output in &order {
        match *output {
            Output::Detached(i) => {
                let (signature, direction, target) = &detached_outputs[i];
                if !reasoning_signatures.contains(signature) {
                    append_detached(&mut outputs, signature, direction, target);
                }
            }
            Output::Reasoning(i) => {
                let (text, signature, direction, target) = &reasoning_outputs[i];
                let reasoning_id = if reasoning_outputs.len() > 1 {
                    [b"rs_", &rid[..], format!("_{i}").as_bytes()].concat()
                } else {
                    [&b"rs_"[..], &rid].concat()
                };
                let mut item = br#"{"id":"","type":"reasoning","encrypted_content":""}"#.to_vec();
                gj::set_str(&mut item, "id", &reasoning_id);
                let encrypted = if !signature.is_empty() && !direction.is_empty() {
                    encrypted_content(ctx.model, signature, direction, target)
                } else {
                    signature.clone()
                };
                gj::set_str(&mut item, "encrypted_content", &encrypted);
                if !text.is_empty() {
                    let mut summary = br#"{"type":"summary_text","text":""}"#.to_vec();
                    gj::set_str(&mut summary, "text", text);
                    gj::set_raw(&mut item, "summary", gj::join(&[summary]));
                }
                outputs.push(item);
            }
            Output::Message(i) => {
                if has_grounding && !ws_appended {
                    outputs.push(ws_item.clone());
                    ws_appended = true;
                }
                let (text, signatures) = &message_outputs[i];
                for signature in signatures {
                    if !reasoning_signatures.contains(signature) {
                        append_detached(&mut outputs, signature, NEXT, TEXT);
                    }
                }
                let id = [b"msg_", &rid[..], format!("_{i}").as_bytes()].concat();
                let annotations = citations.get(&(i as i64)).cloned().unwrap_or_default();
                let status = if active_message == Some(i) { status } else { "completed" };
                outputs.push(message_item(&id, text, status, &annotations));
            }
            Output::Function(i) => {
                let (item, signature) = &function_outputs[i];
                append_detached(&mut outputs, signature, NEXT, FUNCTION);
                outputs.push(item.clone());
            }
        }
    }
    if has_grounding && !ws_appended {
        outputs.push(ws_item);
    }
    if !outputs.is_empty() {
        gj::set_raw(&mut resp, "output", gj::join(&outputs));
    }
    if has_grounding {
        gj::set_int(&mut resp, "tool_usage.web_search.num_requests", 1);
    }
    let mut usage = Usage::default();
    if usage.merge(&root) {
        gj::set_raw(&mut resp, "usage", usage.json());
    }
    Ok(resp)
}

/// Gives the buffered `answer` to `upstream` the usage its stream reports
/// ([`GoStream::report_usage_only`]).
pub(crate) fn report_usage(answer: &mut Vec<u8>, upstream: &[u8]) {
    let mut usage = Usage {
        reported: true,
        ..Usage::default()
    };
    if usage.merge(&unwrap_response_root(gj::parse(upstream))) {
        gj::set_raw(answer, "usage", usage.json());
    }
}
