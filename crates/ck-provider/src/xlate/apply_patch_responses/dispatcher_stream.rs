//! The dispatcher state applied to a whole stream.

use super::*;

impl State {
    fn unfinished_dispatcher(&self) -> bool {
        self.records.iter().any(|c| !c.namespace.is_empty() && !c.completed)
    }

    fn fail(&mut self, err: String) -> Transformed {
        if self.failed {
            return (vec![], Some(err));
        }
        self.failed = true;
        self.clear();
        self.bridge.fail(&err)
    }

    /// Transform: one upstream event payload (no SSE framing) in; client payloads out.
    pub fn transform(&mut self, event: &[u8]) -> Transformed {
        if self.failed || self.transport_done {
            return (vec![], None);
        }
        if self.active && trim_space(event) == b"[DONE]" {
            if let Err(err) = self.finish() {
                return self.fail(err);
            }
            self.transport_done = true;
            return (vec![event.to_vec()], None);
        }
        if self.closed {
            return (vec![], None);
        }
        let original = self.upstream.take().unwrap_or_else(|| event.to_vec());
        let mut event = event.to_vec();
        let event_copy = event.clone();
        let root = gj::parse(&event_copy);
        let kind = str_of(&root.get("type"));
        let mut preceding = vec![];
        if is_terminal(&kind) {
            let original_items = gj::get(&original, "response.output").array();
            for (i, item) in root.get("response.output").array().iter().enumerate() {
                let mut done = br#"{"type":"response.output_item.done"}"#.to_vec();
                gj::set_raw(&mut done, "item", &item.raw);
                // Explicit IDs beat array position in a sparse terminal snapshot.
                let mut call = self.dispatcher(&gj::parse(&done));
                let id = item.get("id").bytes();
                let call_id = item.get("call_id").bytes();
                if call.is_none() && id.is_empty() && call_id.is_empty() {
                    gj::set_int(&mut done, "output_index", i as i64);
                    call = self.dispatcher(&gj::parse(&done));
                }
                let Some(c) = call else { continue };
                if self.records[c].ordinary {
                    continue;
                }
                let index = if self.records[c].index >= 0 {
                    self.records[c].index
                } else {
                    i as i64
                };
                gj::set_int(&mut done, "output_index", index);
                let mut original_done = done.clone();
                // Filtering may shift positions; restoration keeps both IDs.
                let matches = |candidate: &Res<'_>| {
                    *candidate.get("id").bytes() == *id && *candidate.get("call_id").bytes() == *call_id
                };
                if i < original_items.len() && matches(&original_items[i]) {
                    original_done = done.clone();
                    gj::set_raw(&mut original_done, "item", &original_items[i].raw);
                } else if (!id.is_empty() || !call_id.is_empty())
                    && let Some(found) = original_items.iter().find(|candidate| matches(candidate))
                {
                    original_done = done.clone();
                    gj::set_raw(&mut original_done, "item", &found.raw);
                }
                let events = match self.expand_dispatcher(done, &original_done) {
                    Ok(events) => events,
                    Err(err) => return self.fail(err),
                };
                if let Some(last) = events.last() {
                    let item = gj::get(last, "item").raw.to_vec();
                    gj::set_raw(&mut event, &format!("response.output.{i}"), item);
                }
                preceding.extend(events);
            }
            if self.unfinished_dispatcher() {
                return self.fail("incomplete apply_patch namespace dispatcher received from upstream".into());
            }
            // Unproven candidates stay ordinary; the bridge resolves or flushes them.
            for call in &mut self.records {
                if call.namespace.is_empty() && !call.ordinary {
                    preceding.append(&mut call.events);
                }
            }
        }
        let expanded = match self.expand_dispatcher(event, &original) {
            Ok(events) => events,
            Err(err) => return self.fail(err),
        };
        preceding.extend(expanded);
        let mut out = vec![];
        for e in preceding {
            let (converted, err) = self.bridge.transform(&e);
            out.extend(converted);
            if err.is_some() {
                self.failed = true;
                self.clear();
                return (out, err);
            }
        }
        if is_terminal(&kind) || kind == b"response.failed" {
            self.closed = true;
            self.clear();
        }
        (out, None)
    }

    /// Finish: the source response must have closed (and every patch call completed);
    /// the bridge's own Finish only checks arguments.
    pub fn finish(&self) -> Result<(), String> {
        self.bridge.finish()?;
        if self.closed || !self.active {
            return Ok(());
        }
        if self.unfinished_dispatcher() {
            return Err("incomplete apply_patch namespace dispatcher received from upstream".into());
        }
        Err("incomplete apply_patch source response received from upstream".into())
    }

    /// Stream: one upstream SSE line in, client SSE lines out. `event:` lines are held and
    /// renamed to match converted payloads; a premature `[DONE]` fails before any success
    /// marker. Each converted payload is a complete `data: …\n\n` frame.
    pub fn stream(&mut self, line: &[u8]) -> Transformed {
        if !self.active {
            return (vec![line.to_vec()], None);
        }
        if self.failed || self.transport_done {
            return (vec![], None);
        }
        if line.starts_with(b"event:") {
            self.event_line = Some(line.to_vec());
            return (vec![], None);
        }
        let Some(rest) = line.strip_prefix(b"data:") else {
            return (vec![line.to_vec()], None);
        };
        let payload = trim_space(rest);
        let (events, err) = if payload == b"[DONE]" {
            match self.finish() {
                Err(err) => self.fail(err),
                Ok(()) => {
                    // JSON completion and transport completion are separate boundaries.
                    self.transport_done = true;
                    self.clear();
                    self.event_line = None;
                    return (vec![line.to_vec()], None);
                }
            }
        } else {
            self.transform(payload)
        };
        if events.len() == 1 && events[0] == payload && err.is_none() {
            let mut out = vec![];
            if let Some(event_line) = self.event_line.take() {
                out.push(event_line);
            }
            out.push(line.to_vec());
            return (out, None);
        }
        let mut out = vec![];
        for event in &events {
            if let Some(event_line) = &self.event_line {
                if event.as_slice() == payload {
                    out.push(event_line.clone());
                } else {
                    out.push([&b"event: "[..], &gj::get(event, "type").bytes()].concat());
                }
            }
            out.push([&b"data: "[..], event, b"\n\n"].concat());
        }
        self.event_line = None;
        (out, err)
    }

    /// FinishStream: at EOF without a validated completion, the failure once (as SSE).
    pub fn finish_stream(&mut self) -> Transformed {
        if self.failed || self.transport_done {
            return (vec![], None);
        }
        match self.finish() {
            Ok(()) => (vec![], None),
            Err(err) => {
                let (events, err) = self.fail(err);
                let framed = events
                    .into_iter()
                    .map(|e| [&b"data: "[..], &e, b"\n\n"].concat())
                    .collect();
                (framed, err)
            }
        }
    }
}
