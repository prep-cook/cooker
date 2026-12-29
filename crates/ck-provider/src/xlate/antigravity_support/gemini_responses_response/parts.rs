//! Stream start, upstream parts and function calls.

use super::*;

impl State {
    pub(super) fn start(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.response_id = root.get("responseId").bytes().into_owned();
        if self.response_id.is_empty() {
            self.response_id = format!(
                "resp_{:x}_{}",
                now_nanos(),
                RESPONSE_IDS.fetch_add(1, Ordering::Relaxed) + 1
            )
            .into_bytes();
        }
        if !self.response_id.starts_with(b"resp_") {
            self.response_id = [&b"resp_"[..], &self.response_id].concat();
        }
        let create_time = root.get("createTime");
        if create_time.exists()
            && let Some(t) = parse_rfc3339_unix(&create_time.bytes())
        {
            self.created_at = t;
        }
        if self.created_at == 0 {
            self.created_at = now_unix();
        }
        for (name, template) in [
            (
                "response.created",
                &br#"{"type":"response.created","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"in_progress","background":false,"error":null,"output":[]}}"#[..],
            ),
            (
                "response.in_progress",
                br#"{"type":"response.in_progress","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"in_progress","output":[]}}"#,
            ),
        ] {
            let mut payload = template.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut payload, "sequence_number", seq);
            gj::set_str(&mut payload, "response.id", &self.response_id);
            gj::set_int(&mut payload, "response.created_at", self.created_at);
            if !self.response_model.is_empty() {
                gj::set_str(&mut payload, "response.model", &self.response_model);
            }
            out.push(event(name, &payload));
        }
        self.started = true;
        self.next_index = 0;
    }

    pub(super) fn grounding_frame(&mut self, gm: &Res<'_>, out: &mut Vec<Vec<u8>>) {
        self.grounding = ws::merge_grounding_metadata(self.grounding.as_deref(), gm);
        let merged = gj::parse(self.grounding.as_deref().unwrap_or_default()).into_owned();
        let queries = ws::grounding_queries(&merged);
        if !queries.is_empty() {
            if self.ws_query.is_empty() {
                self.ws_query = queries[0].clone();
            }
            self.ws_queries = queries;
        }
        let sources = ws::grounding_sources(&merged);
        if !sources.is_empty() {
            self.ws_sources = sources;
        }
        if !self.ws_opened && ws::has_valid_web_grounding(&merged) {
            self.open_web_search(out);
        }
        self.emit_late_citations(out);
    }

    /// One part of `candidates.0.content.parts`; false stops the chunk (Go's ForEach).
    pub(super) fn part(&mut self, index_in_chunk: i64, part: &Res<'_>, valid: bool, out: &mut Vec<Vec<u8>>) -> bool {
        let explicit = [part.get("partIndex"), part.get("index")]
            .into_iter()
            .find(Res::exists)
            .map_or(-1, |p| p.int());
        let signature = part_signature(&self.model, part);
        let function_call = part.get("functionCall");
        let text = part.get("text");
        let text_value = text.bytes().into_owned();
        let is_thought = part.get("thought").bool();
        let server_tool = is_server_tool_part(part);
        let kind = if server_tool {
            "server_tool"
        } else if is_thought {
            "thought"
        } else if function_call.exists() {
            "function"
        } else if text.exists() {
            "text"
        } else {
            "unknown"
        };
        let current_part_index = self.logical_part_index(explicit, index_in_chunk, kind);

        if self.skip_server_tool_part(
            server_tool,
            is_thought,
            function_call.exists(),
            &text_value,
            &signature,
            out,
        ) {
            return true;
        }
        if function_call.exists() && !self.pending_reasoning_signature.is_empty() {
            let pending = std::mem::take(&mut self.pending_reasoning_signature);
            if signature.is_empty() {
                self.emit_detached_reasoning(&pending, NEXT, FUNCTION, out);
            } else {
                self.emit_trailing_detached_reasoning(&pending, out);
            }
        }
        let reasoning_active = (self.reasoning_opened && !self.reasoning_closed)
            || (!self.reasoning_opened && (!self.reasoning_buf.is_empty() || !self.reasoning_enc.is_empty()));
        if !signature.is_empty() && !is_thought {
            if reasoning_active {
                if self.reasoning_enc.is_empty() || self.reasoning_enc == signature {
                    self.reasoning_enc = signature.clone();
                    (self.reasoning_direction, self.reasoning_target) = if function_call.exists() {
                        (NEXT, FUNCTION)
                    } else if text.exists() && !text_value.is_empty() {
                        (NEXT, TEXT)
                    } else {
                        (STANDALONE, TEXT)
                    };
                    self.seen_reasoning_signatures.insert(signature.clone());
                } else {
                    self.finalize_reasoning(out);
                    if function_call.exists() {
                        self.emit_detached_reasoning(&signature, NEXT, FUNCTION, out);
                    } else if !self.seen_reasoning_signatures.contains(&signature) {
                        self.pending_reasoning_signature = signature.clone();
                    }
                }
                if text.exists() && text_value.is_empty() && !function_call.exists() {
                    self.finalize_reasoning(out);
                    return true;
                }
            } else if function_call.exists() {
                self.emit_detached_reasoning(&signature, NEXT, FUNCTION, out);
            } else if text.exists() && !text_value.is_empty() {
                if !self.pending_reasoning_signature.is_empty() && self.pending_reasoning_signature != signature {
                    let pending = std::mem::take(&mut self.pending_reasoning_signature);
                    self.emit_trailing_detached_reasoning(&pending, out);
                }
                if !self.seen_reasoning_signatures.contains(&signature) {
                    self.pending_reasoning_signature = signature.clone();
                }
            } else if text.exists() {
                let pending = std::mem::take(&mut self.pending_reasoning_signature);
                if !pending.is_empty() && pending != signature {
                    self.emit_trailing_detached_reasoning(&pending, out);
                }
                if self.msg_opened || self.saw_function_call || !self.ws_buffered_deltas.is_empty() {
                    self.emit_trailing_detached_reasoning(&signature, out);
                } else if !self.seen_reasoning_signatures.contains(&signature) {
                    self.pending_reasoning_signature = signature.clone();
                }
                return true;
            }
        }

        if is_thought {
            if !self.ws_buffered_deltas.is_empty() {
                self.finalize_message(out);
            }
            if !self.pending_reasoning_signature.is_empty() && self.msg_opened && !self.msg_closed {
                let pending = std::mem::take(&mut self.pending_reasoning_signature);
                self.emit_trailing_detached_reasoning(&pending, out);
            }
            let mut incoming = vec![];
            if !signature.is_empty() && signature != GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR.as_bytes() {
                let pending = std::mem::take(&mut self.pending_reasoning_signature);
                if !pending.is_empty() && pending != signature {
                    self.emit_detached_reasoning(&pending, STANDALONE, ANY, out);
                }
                incoming = signature.clone();
            } else if !self.pending_reasoning_signature.is_empty() {
                incoming = std::mem::take(&mut self.pending_reasoning_signature);
            }
            if self.reasoning_opened
                && !self.reasoning_closed
                && !incoming.is_empty()
                && !self.reasoning_enc.is_empty()
                && incoming != self.reasoning_enc
            {
                self.finalize_reasoning(out);
                self.reset_reasoning();
            }
            if self.reasoning_closed {
                self.finalize_message(out);
                self.reset_reasoning();
            } else if !self.reasoning_opened && self.reasoning_buf.is_empty() && self.msg_opened && !self.msg_closed {
                self.finalize_message(out);
            }
            if !incoming.is_empty() {
                self.reasoning_enc = incoming.clone();
                self.reasoning_direction = STANDALONE;
                self.reasoning_target = TEXT;
                self.seen_reasoning_signatures.insert(incoming);
            }
            if text.exists() && !text_value.is_empty() {
                self.last_semantic_kind = TEXT;
                self.reasoning_buf.extend_from_slice(&text_value);
                if self.reasoning_opened {
                    let mut msg = self.reasoning_event(br#"{"type":"response.reasoning_summary_text.delta","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"delta":""}"#);
                    gj::set_str(&mut msg, "delta", &text_value);
                    out.push(event("response.reasoning_summary_text.delta", &msg));
                } else {
                    self.reasoning_pending_deltas.push(text_value);
                }
            }
            if !self.reasoning_opened && !self.reasoning_enc.is_empty() {
                self.open_reasoning(out);
            }
            return true;
        }

        if text.exists() && !text_value.is_empty() {
            if signature.is_empty()
                && !self.pending_reasoning_signature.is_empty()
                && ((self.msg_opened && !self.msg_closed) || !self.ws_buffered_deltas.is_empty())
            {
                let pending = std::mem::take(&mut self.pending_reasoning_signature);
                self.emit_trailing_detached_reasoning(&pending, out);
            }
            self.finalize_reasoning(out);
            self.reopen_closed_message();
            if self.web_search_stream_mode && !self.ws_done {
                self.last_semantic_kind = TEXT;
                self.ws_buffered_deltas.push(text_value.clone());
                match self.ws_buffered_parts.last_mut() {
                    Some((index, buffered)) if *index == current_part_index => buffered.extend_from_slice(&text_value),
                    _ => self.ws_buffered_parts.push((current_part_index, text_value)),
                }
                self.text_part_run_active = true;
                return true;
            }
            if !self.msg_opened {
                self.open_message(out);
            }
            self.last_semantic_kind = TEXT;
            self.item_text.extend_from_slice(&text_value);
            self.map_part(current_part_index, &text_value);
            self.text_delta(&text_value, out);
            self.text_part_run_active = true;
            return true;
        }

        if function_call.exists() {
            return self.function_call(&function_call, explicit, valid, out);
        }
        true
    }

    fn skip_server_tool_part(
        &mut self,
        server_tool: bool,
        is_thought: bool,
        has_call: bool,
        text: &[u8],
        signature: &[u8],
        out: &mut Vec<Vec<u8>>,
    ) -> bool {
        if server_tool {
            let pending = std::mem::take(&mut self.pending_reasoning_signature);
            if !pending.is_empty() && matches!(self.last_semantic_kind, TEXT | FUNCTION) {
                self.emit_trailing_detached_reasoning(&pending, out);
            }
            self.finalize_reasoning(out);
            self.finalize_message(out);
            self.last_semantic_kind = "server_tool";
        } else if self.last_semantic_kind != "server_tool" || is_thought || has_call || !text.is_empty() {
            return false;
        }
        if !signature.is_empty() {
            self.seen_reasoning_signatures.insert(signature.to_vec());
        }
        true
    }

    fn logical_part_index(&mut self, explicit: i64, index_in_chunk: i64, kind: &'static str) -> i64 {
        if explicit >= 0 {
            self.current_logical_part_index = explicit;
            self.current_part_kind = kind;
            self.has_seen_first_part = true;
            self.text_part_run_active = kind == "text";
            explicit
        } else if !self.has_seen_first_part {
            self.has_seen_first_part = true;
            self.current_logical_part_index = 0;
            self.current_part_kind = kind;
            if kind == "text" {
                self.text_part_run_active = true;
            }
            0
        } else {
            let advance = index_in_chunk > 0
                || kind != self.current_part_kind
                || kind == "function"
                || (kind == "text" && !self.text_part_run_active);
            if advance {
                self.current_logical_part_index += 1;
                self.current_part_kind = kind;
                self.text_part_run_active = kind == "text";
            }
            self.current_logical_part_index
        }
    }

    fn function_call(&mut self, fc: &Res<'_>, explicit: i64, valid: bool, out: &mut Vec<Vec<u8>>) -> bool {
        // Responses streaming needs message done events before the next output item.
        self.finalize_reasoning(out);
        self.finalize_web_search(out);
        if !self.ws_buffered_deltas.is_empty() {
            self.flush_web_search_buffered_text(out);
        }
        self.finalize_message(out);
        self.last_semantic_kind = FUNCTION;

        let evidence_index = self.evidence.record(&self.identities, fc, explicit, valid);
        let evidence = &self.evidence.items[evidence_index];
        if evidence.apply_patch
            && let Some(err) = evidence.err.clone()
        {
            self.failed(err, out);
            return false;
        }
        if evidence.raw_name.is_empty() {
            return true;
        }
        let raw_name = if evidence.apply_patch {
            evidence.raw_name.clone()
        } else {
            fc.get("name").bytes().into_owned()
        };
        let identity = resolve_identity(&self.identities, self.sanitized_names.as_ref(), &raw_name);
        let args_raw = fc.get("args").raw.to_vec();
        if evidence.apply_patch && evidence.patch_call.is_some() {
            let patch = self.evidence.items[evidence_index].patch_call.as_mut().unwrap();
            if let Err(err) = patch.finish_arguments(&args_raw) {
                self.failed(err, out);
                return false;
            }
            return true;
        }
        let upstream_id = evidence.upstream_id.clone();

        let index = self.next_index;
        self.next_index += 1;
        if identity.apply_patch || identity.tool_search {
            self.func_call_ids.insert(index, upstream_id);
        }
        if self.func_call_ids.get(&index).is_none_or(Vec::is_empty) {
            let id = format!(
                "call_{}_{}",
                now_nanos(),
                FUNCTION_CALL_IDS.fetch_add(1, Ordering::Relaxed) + 1
            );
            self.func_call_ids.insert(index, id.into_bytes());
        }
        let call_id = self.func_call_ids[&index].clone();
        let (name, namespace) = (identity.name.clone(), identity.namespace.clone());
        self.func_names.insert(index, name.clone());
        self.func_namespaces.insert(index, namespace.clone());
        self.func_custom.insert(index, identity.custom);
        if identity.tool_search {
            self.func_tool_search.insert(index);
        }
        let args = if fc.get("args").exists() {
            args_raw
        } else {
            b"{}".to_vec()
        };
        self.func_args.insert(index, args.clone());

        if identity.tool_search {
            let finish = if self.chunk_finish_reason.is_empty() {
                &self.finish_reason
            } else {
                &self.chunk_finish_reason
            };
            let status = if finish.is_empty() {
                "completed"
            } else {
                output_status(terminal_state(finish).1)
            };
            let item = tool_search_call_item(&call_id, "in_progress", &args);
            let seq = self.next_seq();
            out.push(tool_search_call_event("response.output_item.added", seq, index, &item));
            let item = tool_search_call_item(&call_id, status, &args);
            let seq = self.next_seq();
            out.push(tool_search_call_event("response.output_item.done", seq, index, &item));
        } else if identity.custom {
            let item_id = [&b"ctc_"[..], &call_id].concat();
            let mut input = unwrap_custom_tool_input(&args);
            let mut patch: Option<CallState> = None;
            if identity.apply_patch {
                let mut call = CallState {
                    item_id: item_id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    namespace: namespace.clone(),
                    output_index: index,
                    ..Default::default()
                };
                let mut result = call.finish_arguments(&args);
                if !valid {
                    result = Err("invalid Gemini apply_patch response JSON".into());
                }
                match result {
                    Err(err) => {
                        self.failed(err, out);
                        return false;
                    }
                    Ok((_, decoded)) => input = decoded.into_bytes(),
                }
                patch = Some(call);
            }
            self.func_input.insert(index, input.clone());
            let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"in_progress","input":"","call_id":"","name":""}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut item, "sequence_number", seq);
            gj::set_int(&mut item, "output_index", index);
            gj::set_str(&mut item, "item.id", &item_id);
            gj::set_str(&mut item, "item.call_id", &call_id);
            set_identity(&mut item, &name, &namespace, "item");
            out.push(event("response.output_item.added", &item));
            let input_text = String::from_utf8_lossy(&input).into_owned();
            // Gemini delivers complete arguments; this delta is not an early preview.
            if let Some(patch) = &patch
                && !input.is_empty()
            {
                let seq = self.next_seq();
                out.push(event(
                    "response.custom_tool_call_input.delta",
                    &patch.input_delta(&input_text, seq),
                ));
            }
            let mut input_done = br#"{"type":"response.custom_tool_call_input.done","sequence_number":0,"item_id":"","output_index":0,"input":""}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut input_done, "sequence_number", seq);
            gj::set_str(&mut input_done, "item_id", &item_id);
            gj::set_int(&mut input_done, "output_index", index);
            gj::set_str(&mut input_done, "input", &input);
            if let Some(patch) = &patch {
                input_done = patch.input_done(&input_text, self.seq);
            }
            out.push(event("response.custom_tool_call_input.done", &input_done));
            let mut item_done = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut item_done, "sequence_number", seq);
            gj::set_int(&mut item_done, "output_index", index);
            gj::set_str(&mut item_done, "item.id", &item_id);
            gj::set_str(&mut item_done, "item.input", &input);
            gj::set_str(&mut item_done, "item.call_id", &call_id);
            set_identity(&mut item_done, &name, &namespace, "item");
            out.push(event("response.output_item.done", &item_done));
            if patch.is_some() {
                self.evidence.items[evidence_index].patch_call = patch;
            }
        } else {
            let item_id = [&b"fc_"[..], &call_id].concat();
            let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"function_call","status":"in_progress","arguments":"","call_id":"","name":""}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut item, "sequence_number", seq);
            gj::set_int(&mut item, "output_index", index);
            gj::set_str(&mut item, "item.id", &item_id);
            gj::set_str(&mut item, "item.call_id", &call_id);
            set_identity(&mut item, &name, &namespace, "item");
            out.push(event("response.output_item.added", &item));
            if !args.is_empty() {
                let mut delta = br#"{"type":"response.function_call_arguments.delta","sequence_number":0,"item_id":"","output_index":0,"delta":""}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut delta, "sequence_number", seq);
                gj::set_str(&mut delta, "item_id", &item_id);
                gj::set_int(&mut delta, "output_index", index);
                gj::set_str_no_html(&mut delta, "delta", &args);
                out.push(event("response.function_call_arguments.delta", &delta));
            }
            self.function_call_done(index, &call_id, &args, &name, &namespace, out);
        }
        self.saw_function_call = true;
        true
    }

    fn function_call_done(
        &mut self,
        index: i64,
        call_id: &[u8],
        args: &[u8],
        name: &[u8],
        namespace: &[u8],
        out: &mut Vec<Vec<u8>>,
    ) {
        let item_id = [&b"fc_"[..], call_id].concat();
        let mut done = br#"{"type":"response.function_call_arguments.done","sequence_number":0,"item_id":"","output_index":0,"arguments":""}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut done, "sequence_number", seq);
        gj::set_str(&mut done, "item_id", &item_id);
        gj::set_int(&mut done, "output_index", index);
        gj::set_str_no_html(&mut done, "arguments", args);
        out.push(event("response.function_call_arguments.done", &done));
        let mut item_done = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item_done, "sequence_number", seq);
        gj::set_int(&mut item_done, "output_index", index);
        gj::set_str(&mut item_done, "item.id", &item_id);
        gj::set_str_no_html(&mut item_done, "item.arguments", args);
        gj::set_str(&mut item_done, "item.call_id", call_id);
        set_identity(&mut item_done, name, namespace, "item");
        out.push(event("response.output_item.done", &item_done));
    }
}
