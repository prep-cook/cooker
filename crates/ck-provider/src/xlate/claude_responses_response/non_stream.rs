//! The non-streaming response.

use super::*;

#[derive(Default)]
struct OutputItem {
    pub(super) kind: &'static str,
    pub(super) id: Vec<u8>,
    pub(super) call_id: Vec<u8>,
    pub(super) name: Vec<u8>,
    pub(super) text: Vec<u8>,
    pub(super) signature: Vec<u8>,
    pub(super) annotations: Vec<Vec<u8>>,
    pub(super) args: Vec<u8>,
    pub(super) results: Option<Vec<u8>>,
    input_snapshot: Vec<u8>,
}

/// Buffered Claude SSE to one Responses object. An invalid or conflicting apply_patch
/// call is an error carrying Go's upstream message (Go's executors answer 502 and drop
/// the body).
pub fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let (body, native_model) = common::claude_messages_json_to_sse(body);
    let body = &*body;
    let request = pick_request(ctx.original_request, ctx.translated_request);
    let tools = Tools::new(request, ctx.tool_search);
    let mut out = br#"{"id":"","object":"response","created_at":0,"status":"completed","background":false,"error":null,"incomplete_details":null,"output":[],"usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{},"total_tokens":0}}"#.to_vec();
    let (mut response_id, mut created_at, mut stop) = (vec![], 0, vec![]);
    let mut usage = Usage::default();
    let mut items: Vec<OutputItem> = vec![];
    let mut by_block: HashMap<i64, usize> = HashMap::new();
    let mut web_by_tool: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut message_count = 0;
    let mut active_message: Option<usize> = None;
    let mut pending_annotations: Vec<Vec<u8>> = vec![];
    let mut identity_conflicts: HashSet<i64> = HashSet::new();
    let mut snapshot_errors: HashSet<i64> = HashSet::new();
    for line in body.split(|&c| c == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(chunk) = line.strip_prefix(b"data:") else {
            continue;
        };
        let root = gj::parse(chunk);
        let ev = root.get("type").bytes().into_owned();
        if ev == b"message_stop" {
            break;
        }
        let new_item =
            |items: &mut Vec<OutputItem>, by_block: &mut HashMap<i64, usize>, kind: &'static str, idx: i64| {
                items.push(OutputItem {
                    kind,
                    ..OutputItem::default()
                });
                by_block.insert(idx, items.len() - 1);
                items.len() - 1
            };
        match ev.as_slice() {
            b"message_start" => {
                let msg = root.get("message");
                if msg.exists() {
                    response_id = msg.get("id").bytes().into_owned();
                    created_at = now_unix();
                    usage.merge(&msg.get("usage"));
                }
            }
            b"content_block_start" => {
                let cb = root.get("content_block");
                if !cb.exists() {
                    continue;
                }
                let idx = root.get("index").int();
                let kind = cb.get("type").bytes().into_owned();
                if kind != b"text" {
                    active_message = None;
                }
                match kind.as_slice() {
                    b"text" => {
                        let i = match active_message {
                            Some(i) => {
                                by_block.insert(idx, i);
                                i
                            }
                            None => {
                                let i = new_item(&mut items, &mut by_block, "message", idx);
                                items[i].id = format!("msg_{}_{message_count}", String::from_utf8_lossy(&response_id))
                                    .into_bytes();
                                message_count += 1;
                                i
                            }
                        };
                        items[i].annotations.append(&mut pending_annotations);
                        active_message = Some(i);
                    }
                    b"tool_use" => {
                        let name = cb.get("name").bytes().into_owned();
                        let kind = if tools.is_tool_search(&name) {
                            "tool_search_call"
                        } else if tools.winner(&name).is_some_and(|w| w.custom) {
                            "custom_tool_call"
                        } else {
                            "function_call"
                        };
                        let i = match by_block.get(&idx) {
                            Some(&i) => i,
                            None => new_item(&mut items, &mut by_block, kind, idx),
                        };
                        let call_id = cb.get("id").bytes().into_owned();
                        if !call_id.is_empty() && !items[i].call_id.is_empty() && call_id != items[i].call_id {
                            identity_conflicts.insert(idx);
                        }
                        if (tools.is_apply_patch(&items[i].name) || tools.is_apply_patch(&name))
                            && (identity_conflicts.contains(&idx) || tools.conflicting(&name, &items[i].name))
                        {
                            return Err(patch_failure());
                        }
                        if !name.is_empty() {
                            items[i].name = name;
                            items[i].kind = kind;
                        }
                        if !call_id.is_empty() {
                            items[i].call_id = call_id;
                        }
                        if let Some(input) = input_snapshot(&cb) {
                            if validate_patch_snapshots(&items[i].input_snapshot, &input.raw).is_err() {
                                snapshot_errors.insert(idx);
                            }
                            items[i].input_snapshot = input.raw.to_vec();
                        }
                        if tools.is_apply_patch(&items[i].name) && snapshot_errors.contains(&idx) {
                            return Err(patch_failure());
                        }
                        let prefix: &[u8] = match items[i].kind {
                            "custom_tool_call" => b"ctc_",
                            "tool_search_call" => TOOL_SEARCH_ID_PREFIX,
                            _ => b"fc_",
                        };
                        items[i].id = [prefix, &items[i].call_id].concat();
                    }
                    b"server_tool_use" => {
                        if cb.get("name").str() != "web_search" {
                            continue;
                        }
                        let tool_use_id = cb.get("id").bytes().into_owned();
                        let i = new_item(&mut items, &mut by_block, "web_search_call", idx);
                        items[i].id = web_search_call_id(&tool_use_id);
                        items[i].call_id = tool_use_id.clone();
                        web_by_tool.insert(tool_use_id, i);
                        let input = cb.get("input");
                        if input.is_object() && !web_search_query(&input.raw).is_empty() {
                            items[i].args.extend_from_slice(&input.raw);
                        }
                    }
                    b"web_search_tool_result" => {
                        if let Some(&i) = web_by_tool.get(&*cb.get("tool_use_id").bytes()) {
                            items[i].results = web_search_results(&cb.get("content"));
                        }
                    }
                    b"thinking" | b"redacted_thinking" => {
                        let i = new_item(&mut items, &mut by_block, "reasoning", idx);
                        items[i].id = format!("rs_{}_{idx}", String::from_utf8_lossy(&response_id)).into_bytes();
                        items[i].signature = reasoning_carrier(&cb);
                    }
                    _ => {}
                }
            }
            b"content_block_delta" => {
                let d = root.get("delta");
                if !d.exists() {
                    continue;
                }
                let item = by_block.get(&root.get("index").int()).copied();
                let kind = item.map(|i| items[i].kind);
                match &*d.get("type").bytes() {
                    b"text_delta" if kind == Some("message") => {
                        let t = d.get("text");
                        if t.exists() {
                            items[item.unwrap()].text.extend_from_slice(&t.bytes());
                        }
                    }
                    b"input_json_delta"
                        if matches!(
                            kind,
                            Some("function_call" | "custom_tool_call" | "tool_search_call" | "web_search_call")
                        ) =>
                    {
                        let pj = d.get("partial_json");
                        if pj.exists() {
                            items[item.unwrap()].args.extend_from_slice(&pj.bytes());
                        }
                    }
                    b"thinking_delta" if kind == Some("reasoning") => {
                        let t = d.get("thinking");
                        if t.exists() {
                            items[item.unwrap()].text.extend_from_slice(&t.bytes());
                        }
                    }
                    b"signature_delta" if kind == Some("reasoning") => {
                        let sig = d.get("signature").bytes();
                        if !sig.is_empty() {
                            items[item.unwrap()].signature = sig.into_owned();
                        }
                    }
                    b"citations_delta" => {
                        let citation = d.get("citation");
                        if citation.exists()
                            && let Some(v) = citation.value_json()
                        {
                            match (kind, active_message) {
                                (Some("message"), _) => items[item.unwrap()].annotations.push(v),
                                (_, Some(a)) => items[a].annotations.push(v),
                                _ => pending_annotations.push(v),
                            }
                        }
                    }
                    _ => {}
                }
            }
            b"message_delta" => {
                usage.merge(&root.get("usage"));
                let v = root.get("delta.stop_reason");
                if v.exists() {
                    stop = v.bytes().into_owned();
                }
            }
            _ => {}
        }
    }
    let status = output_status(&stop);
    gj::set_str(&mut out, "id", &response_id);
    gj::set_int(&mut out, "created_at", created_at);
    gj::set_str(&mut out, "status", status);
    if let Some(details) = incomplete_details(&stop) {
        gj::set_raw(&mut out, "incomplete_details", details);
    }
    copy_request_fields(&mut out, request, "", Echo::default());
    // A native response's model is authoritative.
    if !native_model.is_empty() {
        gj::set_str(&mut out, "model", &native_model);
    }
    let mut outputs = vec![];
    let count = items.len();
    for (i, it) in items.iter().enumerate() {
        let item_status = if status == "incomplete" && i == count - 1 {
            "incomplete"
        } else {
            "completed"
        };
        let item = match it.kind {
            "reasoning" => {
                let mut item =
                    br#"{"id":"","type":"reasoning","status":"completed","encrypted_content":"","summary":[]}"#
                        .to_vec();
                gj::set_str(&mut item, "id", &it.id);
                gj::set_str(&mut item, "status", item_status);
                gj::set_str(&mut item, "encrypted_content", &it.signature);
                let mut summary = br#"{"type":"summary_text","text":""}"#.to_vec();
                gj::set_str(&mut summary, "text", &it.text);
                gj::set_raw(&mut item, "summary", gj::join(&[summary]));
                item
            }
            "web_search_call" => {
                let mut item = web_search_item(&it.call_id, &web_search_query(&it.args), it.results.as_ref());
                gj::set_str(&mut item, "status", item_status);
                item
            }
            "message" => {
                let mut item = br#"{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}"#.to_vec();
                gj::set_str(&mut item, "id", &it.id);
                gj::set_str(&mut item, "status", item_status);
                gj::set_str(&mut item, "content.0.text", &it.text);
                if !it.annotations.is_empty() {
                    gj::set_raw(&mut item, "content.0.annotations", annotations_json(&it.annotations));
                }
                item
            }
            "tool_search_call" => {
                tool_search_call_item(&it.call_id, tool_search_call_status(item_status, &it.args), &it.args)
            }
            "custom_tool_call" => {
                let mut item =
                    br#"{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}"#
                        .to_vec();
                gj::set_str(&mut item, "id", &it.id);
                gj::set_str(&mut item, "status", item_status);
                let input = if tools.is_apply_patch(&it.name) {
                    let mut call = CallState::default();
                    call.push_arguments(&it.args).map_err(|_| patch_failure())?;
                    let (_, full) =
                        finish_patch_arguments(&mut call, &it.args, &it.input_snapshot).map_err(|_| patch_failure())?;
                    full.into_bytes()
                } else {
                    unwrap_custom_tool_input(&it.args)
                };
                gj::set_str(&mut item, "input", input);
                gj::set_str(&mut item, "call_id", &it.call_id);
                tools.identity(item, request, &it.name, "")
            }
            _ => {
                let mut args = it.args.clone();
                if args.is_empty() && item_status == "completed" {
                    args = b"{}".to_vec();
                }
                let mut item =
                    br#"{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}"#
                        .to_vec();
                gj::set_str(&mut item, "id", &it.id);
                gj::set_str(&mut item, "status", item_status);
                gj::set_str_no_html(&mut item, "arguments", &args);
                gj::set_str(&mut item, "call_id", &it.call_id);
                tools.identity(item, request, &it.name, "")
            }
        };
        outputs.push(item);
    }
    if !outputs.is_empty() {
        gj::set_raw(&mut out, "output", gj::join(&outputs));
    }
    let (input, output, total, cached) = usage.totals();
    for (path, v) in [
        ("usage.input_tokens", input),
        ("usage.input_tokens_details.cached_tokens", cached),
        ("usage.output_tokens", output),
        ("usage.total_tokens", total),
    ] {
        if v != 0 {
            gj::set_int(&mut out, path, v);
        }
    }
    let reasoning_len: usize = items
        .iter()
        .filter(|i| i.kind == "reasoning")
        .map(|i| i.text.len())
        .sum();
    let reasoning_tokens = (reasoning_len / 4) as i64;
    if reasoning_tokens > 0 {
        gj::set_int(
            &mut out,
            "usage.output_tokens_details.reasoning_tokens",
            reasoning_tokens,
        );
    }
    Ok(out)
}
