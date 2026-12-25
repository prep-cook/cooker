//! Function call tracking and ordering of the Codex to Claude stream.

use super::*;

impl State {
    fn call_for_keys(&self, keys: &[Vec<u8>]) -> Option<usize> {
        keys.iter().find_map(|k| self.by_key.get(k).copied())
    }

    /// codexFunctionCallForEvent: by alias, or the last call when the event has no keys.
    pub(super) fn call_for_event(&self, root: &Res<'_>, item: &Res<'_>) -> Option<usize> {
        let keys = call_keys(root, item);
        if keys.is_empty() {
            self.last
        } else {
            self.call_for_keys(&keys)
        }
    }

    fn add_aliases(&mut self, call: usize, keys: Vec<Vec<u8>>) {
        for key in keys {
            self.by_key.insert(key, call);
        }
    }

    fn new_call(&mut self) -> usize {
        self.calls.push(Call {
            block_index: -1,
            ..Default::default()
        });
        let call = self.calls.len() - 1;
        self.queue.push(call);
        call
    }

    /// recordCodexFunctionCall.
    pub(super) fn record_call(&mut self, root: &Res<'_>, item: &Res<'_>) -> usize {
        let keys = call_keys(root, item);
        let call = match self.call_for_keys(&keys) {
            Some(call) => call,
            None => self.new_call(),
        };
        self.add_aliases(call, keys);
        self.last = Some(call);
        call
    }

    /// updateCodexFunctionCallIdentity.
    pub(super) fn update_identity(&mut self, call: usize, root: &Res<'_>, item: &Res<'_>) {
        let call_id = item.get("call_id").bytes();
        if !call_id.is_empty() {
            self.calls[call].call_id = call_id.into_owned();
        }
        let name = item.get("name").bytes();
        if !name.is_empty() {
            self.calls[call].name = name.into_owned();
        }
        self.add_aliases(call, call_keys(root, item));
    }

    /// updateCodexFunctionCallArguments: deltas accumulate; a full value replaces the
    /// buffer unless deltas arrived and it does not extend them.
    pub(super) fn update_arguments(&mut self, call: usize, arguments: &[u8], delta: bool) {
        let call = &mut self.calls[call];
        if arguments.is_empty() {
            return;
        }
        if delta {
            call.arguments.extend_from_slice(arguments);
            call.has_delta = true;
        } else if !call.has_delta || arguments.starts_with(&call.arguments) {
            call.arguments = arguments.to_vec();
        }
    }

    pub(super) fn argument_delta(out: &mut Vec<u8>, partial: &[u8], index: i64) {
        let mut payload = indexed(
            br#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#,
            index,
        );
        gj::set_str(&mut payload, "delta.partial_json", partial);
        event(out, "content_block_delta", &payload);
    }

    /// appendCodexFunctionCallBufferedArguments.
    pub(super) fn buffered_arguments(&mut self, call: usize, out: &mut Vec<u8>) {
        let c = &self.calls[call];
        if self.active != Some(call) || !c.started || c.closed || c.emitted >= c.arguments.len() {
            return;
        }
        Self::argument_delta(out, &c.arguments[c.emitted..], c.block_index);
        self.calls[call].emitted = self.calls[call].arguments.len();
    }

    /// appendCodexFunctionCallQueue: closes the active call once done and starts the next
    /// named one.
    pub(super) fn run_queue(&mut self, out: &mut Vec<u8>) {
        loop {
            if let Some(active) = self.active {
                self.buffered_arguments(active, out);
                if !self.calls[active].done {
                    return;
                }
                let index = self.calls[active].block_index;
                event(
                    out,
                    "content_block_stop",
                    &indexed(br#"{"type":"content_block_stop","index":0}"#, index),
                );
                if self.block_index <= index {
                    self.block_index = index + 1;
                }
                self.calls[active].closed = true;
                self.active = None;
                if let Some(position) = self.queue.iter().position(|&c| c == active) {
                    self.queue.remove(position);
                }
            }
            while self.queue.first().is_some_and(|&c| self.calls[c].closed) {
                self.queue.remove(0);
            }
            let Some(&call) = self.queue.first() else {
                return;
            };
            if self.calls[call].name.is_empty() {
                return;
            }
            self.calls[call].block_index = self.block_index;
            let c = &self.calls[call];
            let mut start = indexed(
                br#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"","name":"","input":{}}}"#,
                c.block_index,
            );
            gj::set_str(
                &mut start,
                "content_block.id",
                shorten_call_id(&sanitize_claude_tool_id(&c.call_id)),
            );
            let names = short_to_original(&self.original);
            let name = names.get(&c.name).cloned().unwrap_or_else(|| c.name.clone());
            gj::set_str(&mut start, "content_block.name", &name);
            event(out, "content_block_start", &start);
            if c.emit_initial_empty_delta {
                Self::argument_delta(out, b"", c.block_index);
            }
            self.calls[call].started = true;
            self.active = Some(call);
            self.has_emitted_tool_use = true;
            self.buffered_arguments(call, out);
        }
    }

    /// appendCodexFunctionCallsFromTerminal: calls listed in the terminal response close
    /// (and unnamed ones are dropped) before message_delta.
    pub(super) fn calls_from_terminal(&mut self, response: &Res<'_>, out: &mut Vec<u8>) {
        response.get("output").each(|index, item| {
            if item.get("type").bytes().as_ref() != b"function_call" {
                return true;
            }
            let mut keys = call_keys(&Res::default(), &item);
            let mut add = |key: Vec<u8>| {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            };
            let output_index = item.get("output_index");
            if output_index.exists() {
                add([&b"output:"[..], &output_index.raw].concat());
            }
            if index.exists() {
                add([&b"output:"[..], &index.bytes()].concat());
            }
            let call = match self.call_for_keys(&keys) {
                Some(call) => call,
                None => self.new_call(),
            };
            self.add_aliases(call, keys);
            self.update_identity(call, &Res::default(), &item);
            self.update_arguments(call, &item.get("arguments").bytes(), false);
            self.calls[call].done = true;
            true
        });
        let mut queued = vec![];
        for &call in &self.queue {
            let c = &mut self.calls[call];
            if c.closed {
                continue;
            }
            if c.name.is_empty() {
                c.closed = true;
                continue;
            }
            c.done = true;
            queued.push(call);
        }
        self.queue = queued;
        self.run_queue(out);
        self.by_key.clear();
        self.queue.clear();
        self.active = None;
        self.last = None;
    }

    pub(super) fn append_deferred(&mut self, out: &mut Vec<u8>) {
        for event in std::mem::take(&mut self.deferred) {
            for chunk in self.translate(&event) {
                out.extend_from_slice(&chunk);
            }
        }
    }
}
