//! Step start and delta events of the Interactions to Responses stream.

use super::*;

impl ToResponses {
    /// interactionsResolveStepIndex: the output index of a step event, recording identity
    /// conflicts; `Err` when an apply_patch call is involved in one.
    pub(super) fn resolve_index(&mut self, explicit: &Res<'_>, step: &Res<'_>, fallback: i64) -> Result<i64, ()> {
        let step_index = step.get("index");
        let indexed = explicit.exists() || step_index.exists();
        let mut index = if explicit.exists() {
            explicit.int()
        } else if step_index.exists() {
            step_index.int()
        } else {
            fallback
        };
        let item_id = string(&step.get("id"));
        let call_id = string(&step.get("call_id"));
        let mut matched: HashSet<i64> = HashSet::new();
        if !item_id.is_empty()
            && let Some(&i) = self.item_identity_indexes.get(&item_id)
        {
            matched.insert(i);
        }
        if !call_id.is_empty()
            && let Some(&i) = self.call_identity_indexes.get(&call_id)
        {
            matched.insert(i);
        }
        if !indexed && let Some(&min) = matched.iter().min() {
            index = min;
        }
        for (&i, call) in &self.calls {
            let by_item = !item_id.is_empty() && (call.item_id_seen || call.added) && item_id == call.id;
            let by_call = !call_id.is_empty() && (call.call_id_seen || call.added) && call_id == call.call_id;
            if by_item || by_call {
                if !indexed && (matched.is_empty() || i < index) {
                    index = i;
                }
                matched.insert(i);
            }
        }
        if !indexed && matched.is_empty() {
            let found = self
                .item_ids
                .iter()
                .filter(|(_, id)| !item_id.is_empty() && **id == item_id)
                .map(|(&i, _)| i)
                .min();
            match found {
                Some(i) => index = i,
                None if !item_id.is_empty() || !call_id.is_empty() => {
                    while self.calls.contains_key(&index) || !self.item_type(index).is_empty() {
                        index += 1;
                    }
                }
                None => {}
            }
        }
        let mut related: HashSet<i64> = HashSet::from([index]);
        if explicit.exists() {
            related.insert(explicit.int());
        }
        if step_index.exists() {
            related.insert(step_index.int());
        }
        let mut conflict =
            matched.len() > 1 || (explicit.exists() && step_index.exists() && explicit.int() != step_index.int());
        for &i in &matched {
            related.insert(i);
            if (explicit.exists() && explicit.int() != i) || (step_index.exists() && step_index.int() != i) {
                conflict = true;
            }
        }
        let mut patch_related = self.is_patch(&step.get("name").bytes());
        for i in &related {
            if let Some(call) = self.calls.get(i) {
                patch_related = patch_related || call.patch.is_some() || self.is_patch(&call.raw_name);
                if (!item_id.is_empty() && call.item_id_seen && item_id != call.id)
                    || (!call_id.is_empty() && call.call_id_seen && call_id != call.call_id)
                {
                    conflict = true;
                }
            }
        }
        if conflict {
            for i in &related {
                self.pending_identity_errors.insert(*i);
                if let Some(call) = self.calls.get_mut(i) {
                    call.pending_error = true;
                }
            }
        }
        if !item_id.is_empty() {
            self.item_identity_indexes.entry(item_id).or_insert(index);
        }
        if !call_id.is_empty() {
            self.call_identity_indexes.entry(call_id).or_insert(index);
        }
        if patch_related && related.iter().any(|i| self.pending_identity_errors.contains(i)) {
            return Err(());
        }
        Ok(index)
    }

    /// responsesCreatedEvent.
    pub(super) fn created(&mut self, root: &Res<'_>) -> Vec<u8> {
        let mut payload = br#"{"type":"response.created","response":{"id":"","object":"response","status":"in_progress","model":"","output":[]}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        let id = first_nonblank(&[&root.get("interaction.id").bytes(), &root.get("id").bytes()]);
        if !id.is_empty() {
            self.id = id.clone();
        }
        gj::set_str(&mut payload, "response.id", &id);
        gj::set_str(&mut payload, "response.model", &self.model);
        let environment = first_nonblank(&[
            &root.get("interaction.environment_id").bytes(),
            &root.get("environment_id").bytes(),
            &root.get("environment.id").bytes(),
            &root.get("interaction.environment.id").bytes(),
        ]);
        if !environment.is_empty() {
            self.environment = environment.clone();
            gj::set_str(&mut payload, "response.environment_id", &environment);
        }
        let mut request_model = request_model_name(&self.original, &self.translated);
        if request_model.is_empty() {
            request_model = self.model.as_bytes().to_vec();
        }
        if !request_model.is_empty() {
            gj::set_str(&mut payload, "response.model", &request_model);
        }
        sse_event("response.created", &payload)
    }

    /// interactionsStepStartToResponses.
    pub(super) fn step_start(&mut self, root: &Res<'_>) -> Vec<Vec<u8>> {
        let step = root.get("step");
        let Ok(index) = self.resolve_index(&root.get("index"), &step, 0) else {
            return self.failure();
        };
        let kind = string(&step.get("type"));
        let bridge = self.has_patch_bridge();
        if let Some(call) = self.calls.get(&index)
            && (call.patch.is_some() || self.is_patch(&call.raw_name) || (call.raw_name.is_empty() && bridge))
        {
            return self.update_call(index, &step, true);
        }
        let fallback = fallback_item_id(&self.item_prefix, index);
        let item_id = first_nonblank(&[&step.get("id").bytes(), &step.get("call_id").bytes(), &fallback]);
        if kind == b"function_call" {
            return self.update_call(index, &step, true);
        }
        self.item_ids.insert(index, item_id.clone());
        self.item_types.insert(index, kind.clone());
        match kind.as_slice() {
            b"model_output" => {
                let mut added = br#"{"type":"response.output_item.added","output_index":0,"item":{"id":"","type":"message","status":"in_progress","role":"assistant","content":[]}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut added, "sequence_number", seq);
                gj::set_int(&mut added, "output_index", index);
                gj::set_str(&mut added, "item.id", &item_id);
                let mut part = br#"{"type":"response.content_part.added","output_index":0,"content_index":0,"item_id":"","part":{"type":"output_text","text":""}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut part, "sequence_number", seq);
                gj::set_int(&mut part, "output_index", index);
                gj::set_str(&mut part, "item_id", &item_id);
                vec![
                    sse_event("response.output_item.added", &added),
                    sse_event("response.content_part.added", &part),
                ]
            }
            b"thought" => {
                let mut added = br#"{"type":"response.output_item.added","output_index":0,"item":{"id":"","type":"reasoning","status":"in_progress","encrypted_content":"","summary":[]}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut added, "sequence_number", seq);
                gj::set_int(&mut added, "output_index", index);
                gj::set_str(&mut added, "item.id", &item_id);
                let signature = encrypted_content(&self.encrypted.get(&index).cloned().unwrap_or_default());
                if !signature.is_empty() {
                    gj::set_str(&mut added, "item.encrypted_content", &signature);
                }
                let mut part = br#"{"type":"response.reasoning_summary_part.added","item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut part, "sequence_number", seq);
                gj::set_str(&mut part, "item_id", &item_id);
                gj::set_int(&mut part, "output_index", index);
                vec![
                    sse_event("response.output_item.added", &added),
                    sse_event("response.reasoning_summary_part.added", &part),
                ]
            }
            _ => vec![],
        }
    }

    pub(super) fn arguments_delta_event(&mut self, index: i64, item_id: &[u8], arguments: &[u8]) -> Vec<u8> {
        let mut payload =
            br#"{"type":"response.function_call_arguments.delta","output_index":0,"item_id":"","delta":""}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        gj::set_int(&mut payload, "output_index", index);
        gj::set_str(&mut payload, "item_id", item_id);
        gj::set_str_no_html(&mut payload, "delta", arguments);
        sse_event("response.function_call_arguments.delta", &payload)
    }

    /// interactionsStepDeltaToResponses.
    pub(super) fn step_delta(&mut self, root: &Res<'_>) -> Vec<Vec<u8>> {
        let Ok(index) = self.resolve_index(&root.get("index"), &root.get("step"), 0) else {
            return self.failure();
        };
        let delta = root.get("delta");
        let arguments = string(&delta.get("arguments"));
        let delta_type = string(&delta.get("type"));
        let bridge = self.has_patch_bridge();
        let step_name_patch = self.is_patch(&root.get("step.name").bytes());
        if let Some(call) = self.calls.get(&index)
            && call.source_stopped
            && delta_type == b"arguments_delta"
            && !arguments.is_empty()
        {
            if call.patch.is_some() || self.is_patch(&call.raw_name) || step_name_patch {
                return self.failure();
            }
            if call.raw_name.is_empty() && bridge && !call.pending_error {
                self.calls.get_mut(&index).expect("present").pending_error = true;
            }
        }
        if root.get("step").is_object() {
            let mut updates = self.update_call(index, &root.get("step"), false);
            if self.terminal {
                return updates;
            }
            let mut raw = root.raw.to_vec();
            gj::delete(&mut raw, "step");
            gj::set_int(&mut raw, "index", index);
            updates.extend(self.step_delta(&gj::parse(&raw)));
            return updates;
        }
        match delta_type.as_slice() {
            b"thought_summary" => {
                let text = first_nonblank(&[&delta.get("content.text").bytes(), &delta.get("text").bytes()]);
                if !text.is_empty() {
                    self.summaries.entry(index).or_default().push(text.clone());
                }
                let mut payload = br#"{"type":"response.reasoning_summary_text.delta","item_id":"","output_index":0,"summary_index":0,"delta":""}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut payload, "sequence_number", seq);
                gj::set_str(&mut payload, "item_id", self.item_id(index));
                gj::set_int(&mut payload, "output_index", index);
                gj::set_str(&mut payload, "delta", &text);
                vec![sse_event("response.reasoning_summary_text.delta", &payload)]
            }
            b"thought_signature" => {
                let signature = encrypted_content(&delta.get("signature").bytes());
                if !signature.is_empty() {
                    self.encrypted.insert(index, signature);
                }
                vec![]
            }
            b"arguments_delta" => {
                let invalid = delta.get("invalid_json_str").exists();
                let call = self.calls.entry(index).or_default();
                if invalid {
                    call.pending_error = true;
                    let patch =
                        call.patch.is_some() || self.identities.get(&call.raw_name).is_some_and(|i| i.apply_patch);
                    if patch {
                        return self.failure();
                    }
                }
                if let Some(patch) = &mut call.patch {
                    if call.item_done && !arguments.is_empty() {
                        return self.failure();
                    }
                    call.arguments.extend_from_slice(&arguments);
                    let pushed = patch.push_arguments(&arguments);
                    return match pushed {
                        Ok(delta) => self.patch_delta(index, &delta),
                        Err(_) => self.failure(),
                    };
                }
                if call.item_done {
                    return vec![];
                }
                call.arguments.extend_from_slice(&arguments);
                let collect =
                    call.raw_name.is_empty() || self.identities.get(&call.raw_name).is_some_and(|i| i.apply_patch);
                if !call.source_stopped && collect {
                    call.fragments.push(arguments.clone());
                }
                if call.raw_name.is_empty() || call.custom {
                    return vec![];
                }
                let item_id = self.item_id(index);
                vec![self.arguments_delta_event(index, &item_id, &arguments)]
            }
            _ => {
                let mut payload = br#"{"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"","delta":""}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut payload, "sequence_number", seq);
                gj::set_int(&mut payload, "output_index", index);
                gj::set_str(&mut payload, "item_id", self.item_id(index));
                let text = string(&delta.get("text"));
                if !text.is_empty() {
                    self.texts.entry(index).or_default().extend_from_slice(&text);
                }
                gj::set_str(&mut payload, "delta", &text);
                vec![sse_event("response.output_text.delta", &payload)]
            }
        }
    }
}
