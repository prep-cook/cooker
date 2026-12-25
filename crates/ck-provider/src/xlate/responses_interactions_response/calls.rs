//! Function call updates and patch calls of the stream.

use super::*;

impl ToResponses {
    /// interactionsUpdateFunctionCall: merges a function_call step's identity and
    /// arguments, announcing the output item once its identity is known.
    pub(super) fn update_call(&mut self, index: i64, step: &Res<'_>, initial: bool) -> Vec<Vec<u8>> {
        let step_name = string(&step.get("name"));
        let step_name_patch = self.is_patch(&step_name);
        let identities = &self.identities;
        let call = self.calls.entry(index).or_default();
        let kind = step.get("type");
        if kind.exists() && kind.bytes().as_ref() != b"function_call" {
            call.pending_error = true;
        }
        let raw_name_patch = identities.get(&call.raw_name).is_some_and(|i| i.apply_patch);
        for (value, item) in [(string(&step.get("id")), true), (string(&step.get("call_id")), false)] {
            if value.is_empty() {
                continue;
            }
            let (target, seen) = if item {
                (&mut call.id, &mut call.item_id_seen)
            } else {
                (&mut call.call_id, &mut call.call_id_seen)
            };
            if (*seen || (call.added && !raw_name_patch)) && *target != value {
                call.pending_error = true;
                continue;
            }
            *target = value;
            *seen = true;
        }
        if !step_name.is_empty() {
            if !call.raw_name.is_empty() && call.raw_name != step_name {
                call.pending_error = true;
            } else {
                call.raw_name = step_name.clone();
            }
        }
        if call.pending_error && step_name_patch {
            return self.failure();
        }
        let args = step.get("arguments");
        if args.exists()
            && !(initial
                && !call.has_snapshot
                && call.arguments.is_empty()
                && !call.item_done
                && trim_space(&json_string_value(&args, b"")) == b"{}")
        {
            let arguments = json_string_value(&args, b"{}");
            if !call.added && call.initial_arguments.is_empty() && call.arguments.is_empty() {
                call.initial_arguments = arguments.clone();
            }
            match CallState::default().finish_arguments(&arguments) {
                Err(_) => call.pending_error = true,
                Ok((_, input)) => {
                    if call.has_snapshot && input != call.snapshot_input {
                        call.pending_error = true;
                    }
                    if let Some(patch) = &call.patch
                        && call.item_done
                        && input != patch.decoder.input()
                    {
                        call.pending_error = true;
                    }
                    call.has_snapshot = true;
                    call.snapshot_input = input;
                    call.snapshot_arguments = arguments;
                }
            }
        }
        let call_id_now = call.id.clone();
        let raw_name = call.raw_name.clone();
        self.item_ids.insert(index, call_id_now);
        self.item_types.insert(index, b"function_call".to_vec());
        if raw_name.is_empty() {
            return vec![];
        }
        let identity = self.identities.get(&raw_name).cloned();
        let patch_identity = identity.as_ref().is_some_and(|i| i.apply_patch);
        let antigravity = self.antigravity;
        let envelope_error = self.pending_envelope_error;
        let call = self.calls.get_mut(&index).expect("present");
        match &identity {
            Some(identity) => {
                call.name = identity.name.clone();
                call.namespace = identity.namespace.clone();
                call.custom = identity.custom;
            }
            None => {
                call.name = if antigravity {
                    antigravity_name_to_client(&raw_name)
                } else {
                    raw_name.clone()
                };
            }
        }
        if patch_identity {
            if envelope_error || call.pending_error {
                return self.failure();
            }
            if !(call.item_id_seen && call.call_id_seen) && !call.identity_finalized {
                return vec![];
            }
        } else {
            call.fragments.clear();
            if !call.item_id_seen && !call.added {
                call.id = first_nonblank(&[&call.call_id, &fallback_item_id(&self.item_prefix, index)]);
            }
            if !call.call_id_seen && !call.added {
                call.call_id = call.id.clone();
            }
        }
        let item_id = call.id.clone();
        self.item_ids.insert(index, item_id);
        let mut events = vec![];
        let call = self.calls.get_mut(&index).expect("present");
        let announced = !call.added;
        if announced {
            if !patch_identity && !call.initial_arguments.is_empty() {
                let fragments = std::mem::take(&mut call.arguments);
                call.arguments = [call.initial_arguments.as_slice(), &fragments].concat();
            }
            let (item_type, input_key) = if call.custom {
                ("custom_tool_call", "item.input")
            } else {
                ("function_call", "item.arguments")
            };
            let (id, call_id, name, namespace) = (
                call.id.clone(),
                call.call_id.clone(),
                call.name.clone(),
                call.namespace.clone(),
            );
            call.added = true;
            let mut added = br#"{"type":"response.output_item.added","item":{"status":"in_progress"}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut added, "sequence_number", seq);
            gj::set_int(&mut added, "output_index", index);
            gj::set_str(&mut added, "item.type", item_type);
            gj::set_str(&mut added, input_key, "");
            gj::set_str(&mut added, "item.id", &id);
            gj::set_str(&mut added, "item.call_id", &call_id);
            gj::set_str(&mut added, "item.name", &name);
            if namespace.is_empty() {
                gj::delete(&mut added, "item.namespace");
            } else {
                gj::set_str(&mut added, "item.namespace", &namespace);
            }
            events.push(sse_event("response.output_item.added", &added));
        }
        let call = self.calls.get_mut(&index).expect("present");
        if patch_identity && call.patch.is_none() {
            call.patch = Some(CallState {
                item_id: call.id.clone(),
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                namespace: call.namespace.clone(),
                output_index: index,
                ..CallState::default()
            });
            for fragment in std::mem::take(&mut call.fragments) {
                let pushed = self
                    .calls
                    .get_mut(&index)
                    .and_then(|c| c.patch.as_mut())
                    .expect("patch")
                    .push_arguments(&fragment);
                match pushed {
                    Ok(delta) => events.extend(self.patch_delta(index, &delta)),
                    Err(_) => {
                        events.extend(self.failure());
                        return events;
                    }
                }
            }
        } else if !call.custom && announced && !call.arguments.is_empty() {
            let (id, arguments) = (call.id.clone(), call.arguments.clone());
            events.push(self.arguments_delta_event(index, &id, &arguments));
        }
        let call = self.calls.get_mut(&index).expect("present");
        if call.stop_pending && call.patch.is_some() {
            call.stop_pending = false;
            events.extend(self.step_stop(&index_root(index)));
        }
        events
    }

    /// interactionsFinishPatchCalls.
    pub(super) fn finish_patch_calls(&mut self) -> Vec<Vec<u8>> {
        if self.has_patch_bridge() && self.calls.values().any(|c| c.raw_name.is_empty()) {
            return self.failure();
        }
        let mut indexes: Vec<i64> = self
            .calls
            .iter()
            .filter(|(_, c)| self.is_patch(&c.raw_name) && !c.item_done)
            .map(|(&i, _)| i)
            .collect();
        indexes.sort_unstable();
        let mut events = vec![];
        for index in indexes {
            let call = self.calls.get_mut(&index).expect("present");
            if call.patch.is_none() {
                if !call.item_id_seen {
                    call.id = first_nonblank(&[&call.call_id, &fallback_item_id(&self.item_prefix, index)]);
                }
                if !call.call_id_seen {
                    call.call_id = call.id.clone();
                }
                call.identity_finalized = true;
                events.extend(self.update_call(index, &Res::default(), false));
                if self.terminal {
                    break;
                }
            }
            events.extend(self.step_stop(&index_root(index)));
            if self.terminal {
                break;
            }
        }
        events
    }
}

/// responsesFunctionCallArguments.
pub(super) fn call_arguments(call: &Call) -> Vec<u8> {
    if call.arguments.is_empty() {
        b"{}".to_vec()
    } else {
        call.arguments.clone()
    }
}
