//! Completed, failed and interaction completed events.

use super::*;

impl ToResponses {
    /// responsesCompletedEvent.
    pub(super) fn completed(&mut self, root: &Res<'_>) -> Vec<u8> {
        let interaction = root.get("interaction");
        let status = first_nonblank(&[&interaction.get("status").bytes(), &root.get("status").bytes()]);
        let reason = first_nonblank(&[
            &interaction.get("finish_reason").bytes(),
            &root.get("finish_reason").bytes(),
        ]);
        let incomplete = incomplete_reason(&status, &reason);
        let event_type = if incomplete.is_some() {
            "response.incomplete"
        } else {
            "response.completed"
        };
        let mut payload = br#"{"type":"response.completed","response":{"id":"","object":"response","status":"completed","model":"","output":[],"usage":{}}}"#.to_vec();
        gj::set_str(&mut payload, "type", event_type);
        gj::set_str(
            &mut payload,
            "response.status",
            if incomplete.is_some() {
                "incomplete"
            } else {
                "completed"
            },
        );
        if let Some(reason) = incomplete {
            gj::set_str(&mut payload, "response.incomplete_details.reason", reason);
        }
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        gj::set_str(
            &mut payload,
            "response.id",
            first_nonblank(&[&interaction.get("id").bytes(), &root.get("id").bytes()]),
        );
        gj::set_str(
            &mut payload,
            "response.model",
            first_nonblank(&[&interaction.get("model").bytes(), self.model.as_bytes()]),
        );
        let mut environment = first_nonblank(&[
            &interaction.get("environment_id").bytes(),
            &root.get("environment_id").bytes(),
            &interaction.get("environment.id").bytes(),
            &root.get("environment.id").bytes(),
        ]);
        if environment.is_empty() {
            environment = self.environment.clone();
        }
        if !environment.is_empty() {
            gj::set_str(&mut payload, "response.environment_id", &environment);
        }
        let max = self.item_types.keys().copied().max().unwrap_or(-1);
        let mut items = vec![];
        for index in 0..=max {
            if let Some(kind) = self.item_types.get(&index) {
                items.extend(self.completed_item(index, kind));
            }
        }
        gj::set_items(&mut payload, "response.output", &items);
        set_responses_usage(&mut payload, "response.usage", &interactions_usage(root));
        sse_event(event_type, &payload)
    }

    /// responsesFailedEvent.
    pub(super) fn failed(&mut self, root: &Res<'_>) -> Vec<u8> {
        let mut payload = br#"{"type":"response.failed","response":{"id":"","object":"response","status":"failed","model":"","output":[],"error":{"message":"","code":"","type":"server_error"}}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        let interaction = root.get("interaction");
        let mut id = first_nonblank(&[&interaction.get("id").bytes(), &root.get("id").bytes()]);
        if id.is_empty() {
            id = self.id.clone();
        }
        gj::set_str(&mut payload, "response.id", &id);
        gj::set_str(
            &mut payload,
            "response.model",
            first_nonblank(&[&interaction.get("model").bytes(), self.model.as_bytes()]),
        );
        let mut error = root.get("error");
        if !error.exists() && interaction.exists() {
            error = interaction.get("error");
        }
        let mut message = string(&error.get("message"));
        if message.is_empty() {
            message = b"upstream execution failed".to_vec();
        }
        gj::set_str(&mut payload, "response.error.message", &message);
        let code = string(&error.get("code"));
        if code.is_empty() {
            gj::delete(&mut payload, "response.error.code");
        } else {
            gj::set_str(&mut payload, "response.error.code", &code);
        }
        let mut kind = string(&error.get("type"));
        if kind.is_empty() {
            kind = b"server_error".to_vec();
        }
        gj::set_str(&mut payload, "response.error.type", &kind);
        sse_event("response.failed", &payload)
    }

    /// The `interaction.completed` / `finish` event: settles apply_patch calls named in the
    /// final steps, then completes the response.
    pub(super) fn interaction_completed(&mut self, root: &Res<'_>) -> Vec<Vec<u8>> {
        let mut events = vec![];
        let steps = first_existing(root, &["interaction.steps", "steps"]);
        let bridge = self.has_patch_bridge();
        steps.each(|key, step| {
            let Ok(index) = self.resolve_index(&step.get("index"), &step, key.int()) else {
                events.extend(self.failure());
                return false;
            };
            let step_name = step.get("name").bytes();
            let step_name_patch = self.is_patch(&step_name);
            let call = self.calls.get(&index);
            let skip_call = call.is_none_or(|c| {
                c.patch.is_none() && !self.is_patch(&c.raw_name) && (!bridge || !c.raw_name.is_empty())
            });
            if skip_call {
                if step.get("type").bytes().as_ref() != b"function_call" {
                    return true;
                }
                let unresolved = bridge && (step_name.is_empty() || call.is_some_and(|c| c.raw_name.is_empty()));
                if !step_name_patch && !unresolved {
                    return true;
                }
            }
            events.extend(self.update_call(index, &step, false));
            !self.terminal
        });
        if self.terminal {
            return events;
        }
        events.extend(self.finish_patch_calls());
        if self.terminal {
            return events;
        }
        self.terminal = true;
        events.push(self.completed(root));
        events
    }
}
