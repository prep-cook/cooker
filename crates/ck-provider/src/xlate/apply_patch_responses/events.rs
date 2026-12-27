//! Stream events and whole responses passed through the bridge.

use super::*;

impl Bridge {
    fn patch_event(&mut self, raw: &[u8], r: usize) -> Result<Vec<Vec<u8>>, String> {
        if !self.records[r].identity_ready() {
            return Err("unresolved apply_patch call identity".into());
        }
        let root = gj::parse(raw);
        let kind = str_of(&root.get("type"));
        let item = root.get("item");
        self.converted = true;
        let mut out = vec![];
        if item.exists() {
            if &*item.get("type").bytes() != b"function_call" {
                return Err("conflicting apply_patch call type".into());
            }
            self.snapshot(r, &item.get("arguments"), kind == b"response.output_item.done")?;
        }
        if !self.records[r].added {
            let mut added = if item.exists() {
                item.raw.to_vec()
            } else {
                br#"{"type":"function_call","name":"","arguments":""}"#.to_vec()
            };
            let state = &self.records[r].state;
            gj::set_str(&mut added, "name", &state.name);
            if !state.item_id.is_empty() {
                gj::set_str(&mut added, "id", &state.item_id);
            }
            if !state.call_id.is_empty() {
                gj::set_str(&mut added, "call_id", &state.call_id);
            }
            if !state.namespace.is_empty() {
                gj::set_str(&mut added, "namespace", &state.namespace);
            }
            let restored = self.restore_item(added, r, b"", true);
            let event = self.item_event("response.output_item.added", &restored, r);
            out.push(event);
            self.records[r].added = true;
        }
        match kind.as_slice() {
            b"response.function_call_arguments.delta" => {
                let fragment = str_of(&root.get("delta"));
                if self.records[r].input_done {
                    if !fragment.is_empty() {
                        return Err("apply_patch arguments received after completion".into());
                    }
                    return Ok(out);
                }
                let record = &mut self.records[r];
                record.source.extend_from_slice(&fragment);
                let delta = record.state.push_arguments(&fragment)?;
                if record.has_snapshot {
                    let mut snapshot = InputDecoder::default();
                    let _ = snapshot.finish(&record.snapshot);
                    if !snapshot.input().starts_with(record.state.decoder.input()) {
                        return Err("apply_patch stream conflicts with snapshot".into());
                    }
                }
                if !delta.is_empty() {
                    let sequence = self.next();
                    out.push(self.records[r].state.input_delta(&delta, sequence));
                }
            }
            b"response.function_call_arguments.done" | b"response.output_item.done" => {
                let arguments = if item.exists() {
                    item.get("arguments")
                } else {
                    root.get("arguments")
                };
                if arguments.exists() {
                    self.snapshot(r, &arguments, true)?;
                }
                let record = &mut self.records[r];
                let last = if record.has_snapshot {
                    record.snapshot.clone()
                } else {
                    record.source.clone()
                };
                let (tail, input) = record.state.finish_arguments(&last)?;
                if !record.input_done {
                    if !tail.is_empty() && !record.source.is_empty() {
                        let sequence = self.next();
                        out.push(self.records[r].state.input_delta(&tail, sequence));
                    }
                    let sequence = self.next();
                    out.push(self.records[r].state.input_done(&input, sequence));
                    self.records[r].input_done = true;
                }
                if kind == b"response.output_item.done" && !self.records[r].item_done {
                    let completed = self.restore_item(item.raw.to_vec(), r, input.as_bytes(), false);
                    self.records[r].completed_item = completed.clone();
                    out.push(self.item_event("response.output_item.done", &completed, r));
                    self.records[r].item_done = true;
                }
            }
            _ => {}
        }
        Ok(out)
    }

    fn transform_item_event(&mut self, raw: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let root = gj::parse(raw);
        let root_item = root.get("item");
        let mut item_raw = root_item.raw.to_vec();
        if !root_item.exists() && root.get("name").exists() {
            // Arguments events can carry late names and identities at the root.
            let mut identity = br#"{"type":"function_call"}"#.to_vec();
            for key in ["name", "namespace", "call_id"] {
                let value = root.get(key);
                if value.exists() {
                    AnyValue::from_res(&value).set(&mut identity, key);
                }
            }
            item_raw = identity;
        }
        let item = gj::parse(&item_raw);
        let r = self.resolve(&root, &item)?;
        let kind = str_of(&root.get("type"));
        {
            let record = &self.records[r];
            let waiting = (!record.named && (record.kind.is_empty() || record.kind == b"function_call"))
                || (record.patch && !record.identity_ready());
            if waiting {
                if record.patch {
                    let arguments = if root_item.exists() {
                        item.get("arguments")
                    } else {
                        root.get("arguments")
                    };
                    let last = kind == b"response.output_item.done" || kind == b"response.function_call_arguments.done";
                    self.snapshot(r, &arguments, last)?;
                }
                self.records[r].pending.push(raw.to_vec());
                return Ok(vec![]);
            }
        }
        let pending = std::mem::take(&mut self.records[r].pending);
        if self.records[r].patch {
            let mut out = vec![];
            for event in pending.iter().map(Vec::as_slice).chain([raw]) {
                out.extend(self.patch_event(event, r)?);
            }
            return Ok(out);
        }
        let mut out = pending;
        let mut raw = raw.to_vec();
        let namespaced = self
            .tools
            .get(&self.records[r].qualified)
            .is_some_and(|d| !d.namespace.is_empty());
        if root_item.exists() && self.records[r].kind == b"function_call" && namespaced {
            let restored = self.restore_item(item.raw.to_vec(), r, b"", false);
            gj::set_raw(&mut raw, "item", restored);
        }
        if kind == b"response.output_item.done" && item.exists() {
            self.records[r].item_done = true;
            self.records[r].completed_item = gj::get(&raw, "item").raw.to_vec();
        }
        out.push(raw);
        Ok(out)
    }

    fn envelope(&mut self, raw: &[u8], stream: bool) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
        let root = gj::parse(raw);
        let (path, response) = if root.get("response").exists() {
            ("response.output", root.get("response"))
        } else {
            ("output", root.clone())
        };
        let output = response.get("output").array();
        let mut out = raw.to_vec();
        let mut preceding = vec![];
        let mut seen = HashSet::new();
        let mut items: Vec<Vec<u8>> = vec![];
        for (i, item) in output.iter().enumerate() {
            let mut index = i as i64;
            // A terminal snapshot may omit earlier completed items: position is not identity.
            let id = str_of(&item.get("id"));
            let call_id = str_of(&item.get("call_id"));
            let known = self
                .by_item_id
                .get(&id)
                .or_else(|| self.by_call_id.get(&call_id))
                .copied();
            match known {
                Some(k) if self.records[k].state.output_index >= 0 => index = self.records[k].state.output_index,
                None if !id.is_empty() || !call_id.is_empty() => {
                    if let Some(&previous) = self.by_output_index.get(&index) {
                        let p = &self.records[previous].state;
                        if !p.item_id.is_empty() || !p.call_id.is_empty() {
                            for record in &self.records {
                                if record.state.output_index >= index {
                                    index = record.state.output_index + 1;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            let event_raw = envelope_item(index, item);
            let event = gj::parse(&event_raw);
            let r = self.resolve(&event, item)?;
            seen.insert(r);
            let item_path = format!("{path}.{i}");
            if self.records[r].patch {
                let pending = std::mem::take(&mut self.records[r].pending);
                for source in pending {
                    preceding.extend(self.patch_event(&source, r)?);
                }
                preceding.extend(self.patch_event(&event_raw, r)?);
                let input = self.records[r].state.decoder.input().as_bytes().to_vec();
                let restored = self.restore_item(item.raw.to_vec(), r, &input, false);
                gj::set_raw(&mut out, &item_path, restored);
            } else if &*item.get("type").bytes() == b"function_call"
                && self
                    .tools
                    .get(&self.records[r].qualified)
                    .is_some_and(|d| !d.namespace.is_empty())
            {
                let restored = self.restore_item(item.raw.to_vec(), r, b"", false);
                gj::set_raw(&mut out, &item_path, restored);
            }
            items.push(gj::get(&out, &item_path).raw.to_vec());
        }
        for r in 0..self.records.len() {
            if seen.contains(&r) || (!self.records[r].patch && !self.converted) {
                continue;
            }
            if self.records[r].input_done && !self.records[r].item_done {
                let input = self.records[r].state.decoder.input().as_bytes().to_vec();
                let completed = self.restore_item(
                    br#"{"type":"function_call","status":"completed"}"#.to_vec(),
                    r,
                    &input,
                    false,
                );
                self.records[r].completed_item = completed.clone();
                preceding.push(self.item_event("response.output_item.done", &completed, r));
                self.records[r].item_done = true;
            }
            if self.records[r].item_done {
                let index = self.records[r].state.output_index;
                let index = if index < 0 || index as usize > items.len() {
                    items.len()
                } else {
                    index as usize
                };
                items.insert(index, self.records[r].completed_item.clone());
            }
        }
        if items.len() != output.len() {
            gj::set_raw(&mut out, path, join_raw_array(&items));
        }
        if stream {
            self.finish()?;
            for record in &mut self.records {
                preceding.append(&mut record.pending);
            }
            if self.converted {
                let sequence = self.next();
                gj::set_int(&mut out, "sequence_number", sequence);
            }
        }
        Ok((out, preceding))
    }

    /// Transform: converts one upstream event payload (no SSE framing). A failure is
    /// terminal and emitted once; nothing follows a terminal event.
    pub fn transform(&mut self, event: &[u8]) -> Transformed {
        if self.failed || self.terminal {
            return (vec![], None);
        }
        // A too deep event goes on as it came, as one that is not JSON does: the ingress refuses it.
        if !self.active || gj::too_deep(event) {
            return (vec![event.to_vec()], None);
        }
        let root = gj::parse(event);
        let id = str_of(&root.get("response.id"));
        if !id.is_empty() {
            self.response_id = id;
        }
        let sequence = root.get("sequence_number").int();
        if sequence > self.sequence {
            self.sequence = sequence;
        }
        let kind = str_of(&root.get("type"));
        let result = match kind.as_slice() {
            b"response.output_item.added"
            | b"response.output_item.done"
            | b"response.function_call_arguments.delta"
            | b"response.function_call_arguments.done" => self.transform_item_event(event),
            b"response.completed" | b"response.incomplete" | b"response.done" => {
                self.envelope(event, true).map(|(last, mut preceding)| {
                    preceding.push(last);
                    self.terminal = true;
                    preceding
                })
            }
            b"response.failed" => {
                self.terminal = true;
                Ok(vec![event.to_vec()])
            }
            _ => Ok(vec![event.to_vec()]),
        };
        let mut out = match result {
            Ok(out) => out,
            Err(err) => return self.failure(err),
        };
        // Native custom payloads are opaque; only a stream that acquired a function patch
        // call renumbers its other events.
        let native_custom = kind.starts_with(b"response.custom_tool_call_input.")
            || &*root.get("item.type").bytes() == b"custom_tool_call";
        for event in &mut out {
            let mut sequence = gj::get(event, "sequence_number").int();
            if self.converted && !native_custom && sequence <= self.last_sequence {
                sequence = self.next();
                gj::set_int(event, "sequence_number", sequence);
            }
            if sequence > self.last_sequence {
                self.last_sequence = sequence;
            }
        }
        (out, None)
    }

    /// TransformNonStream: a bare response or a terminal event envelope.
    pub fn transform_non_stream(&mut self, response: &[u8]) -> Result<Vec<u8>, String> {
        if !self.active {
            return Ok(response.to_vec());
        }
        match self.envelope(response, false) {
            Ok((out, _)) => Ok(out),
            Err(err) => {
                self.failed = true;
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Finish: rejects acquired calls whose final arguments were never validated.
    pub fn finish(&self) -> Result<(), String> {
        if let Some(err) = &self.error {
            return Err(err.clone());
        }
        if self.terminal {
            return Ok(());
        }
        if self.records.iter().any(|r| r.patch && !r.input_done) {
            return Err("incomplete apply_patch tool arguments received from upstream".into());
        }
        Ok(())
    }
}
