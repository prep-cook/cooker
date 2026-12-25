//! Buffered and streamed reading of the upstream answer.

use super::*;

/// The Execute scan over a buffered SSE body: the first completed or incomplete
/// response, with streamed output items restored, translated for the client.
pub(super) fn buffered(
    req: &ExecRequest,
    mut p: Prepared,
    store: &replay::Store,
    data: &[u8],
) -> Result<Bytes, ExecError> {
    let mut items = OutputItems::default();
    let mut restorer = NamespaceRestorer::new(std::mem::take(&mut p.namespace_tools));
    for line in data.split(|b| *b == b'\n') {
        let Some(rest) = line.strip_prefix(b"data:") else {
            continue;
        };
        let event = trim_space(rest).to_vec();
        p.apply_patch.remember_dispatcher_event(&event);
        let mut event = restorer.restore(event);
        if !p.web_search_alias.is_empty() {
            event = response::restore_web_search_name(event, &p.web_search_alias);
        }
        let (events, bridge_error) = p.apply_patch.transform(&event);
        if bridge_error.is_some() {
            return Err(apply_patch_error());
        }
        for event in events {
            // ObserveResponseModel on every event; ParseCodexUsage on the terminal one.
            if req.usage.enabled() {
                req.usage
                    .response_line(Format::Codex, &response::usage_line(&event, &HTTP_USAGE_EVENTS));
            }
            let kind = gj::get(&event, "type").bytes().into_owned();
            match kind.as_slice() {
                b"response.output_item.done" => items.collect(&event),
                b"response.completed" | b"response.incomplete" => {
                    let completed = items.patch(&event);
                    if kind == b"response.completed" {
                        // Only a completed turn carries replayable terminal state.
                        replay::cache_completed(store, &p.replay_scope, &completed);
                    }
                    let out = translate_non_stream(req, &p, Format::Codex, &completed)?;
                    if response::codex_usage_ok(&event) {
                        req.usage.publish();
                    }
                    return Ok(out);
                }
                _ => {}
            }
        }
    }
    p.apply_patch.finish().map_err(|_| apply_patch_error())?;
    Err(status_err(408, DISCONNECTED))
}

/// Same-format passthrough when no pair is registered (Go's TranslateStream returns
/// the line).
struct Identity;

impl StreamTranslator for Identity {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(vec![Bytes::copy_from_slice(event)])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(Vec::new())
    }
}

/// The ExecuteStream goroutine: Go's line state machine (pending `event:` lines, reasoning
/// summary normalization, namespace and alias restoration, the X Search filter), every
/// resulting line translated for the client.
pub(super) struct Pipeline {
    translator: Box<dyn StreamTranslator>,
    claude: ClaudeInputTokens,
    responses: bool,
    apply_patch: apply_patch::State,
    items: OutputItems,
    restorer: NamespaceRestorer,
    alias: String,
    store: Arc<replay::Store>,
    scope: ReplayScope,
    pending: Option<Vec<u8>>,
    ready: VecDeque<Result<Bytes, ExecError>>,
    done: bool,
    usage: crate::exec::UsageSink,
    /// A completed or incomplete event carried usage (`StreamUsageBuffer.ok`).
    usage_seen: bool,
    capture: wire::Capture,
}

impl Pipeline {
    pub(super) fn new(req: &ExecRequest, p: Prepared, store: Arc<replay::Store>, capture: wire::Capture) -> Self {
        let translator: Box<dyn StreamTranslator> = match crate::xlate::pair(req.response_format, Format::Codex) {
            Some(pair) => (pair.stream)(&ResponseCtx {
                model: &req.model,
                original_request: &p.original_payload,
                translated_request: &p.body,
                tool_search: false,
            }),
            None => Box::new(Identity),
        };
        let original = Bytes::from(p.original_payload.clone());
        Self {
            translator,
            claude: ClaudeInputTokens::new(req.source_format, Format::Codex, req.response_format, original),
            responses: req.response_format == Format::OpenAIResponse,
            apply_patch: p.apply_patch,
            items: OutputItems::default(),
            restorer: NamespaceRestorer::new(p.namespace_tools),
            alias: p.web_search_alias,
            store,
            scope: p.replay_scope,
            pending: None,
            ready: VecDeque::new(),
            done: false,
            usage: req.usage.clone(),
            usage_seen: false,
            capture,
        }
    }

    /// Ends the stream: a Responses client first gets the frame its Go framer flushes.
    fn terminal(&mut self, error: ExecError) {
        wire::publish_failure(&self.usage, &error);
        let flushed = self.translator.flush_frames();
        self.ready.extend(flushed.into_iter().filter(|f| !f.is_empty()).map(Ok));
        self.ready.push_back(Err(error));
        self.done = true;
    }

    /// `TranslateStreamWithClaudeInputTokens` for one line. `None` after a translator
    /// failure, which has ended the stream.
    fn translate(&mut self, line: &[u8]) -> Option<Vec<Bytes>> {
        let mut out = match self.translator.event(line) {
            Ok(out) => out,
            Err(e) => {
                self.terminal(status_err(502, e.to_string()));
                return None;
            }
        };
        out.retain(|f| !f.is_empty());
        if self.translator.tool_input_failed() {
            return Some(out);
        }
        if self.responses {
            for frame in out.iter_mut() {
                *frame = Bytes::from(ensure_responses_usage_details(frame));
            }
        }
        self.claude.apply(&mut out);
        Some(out)
    }

    /// `emitTranslatedLine`; false ends the stream.
    fn emit(&mut self, line: Vec<u8>) -> bool {
        let (lines, bridge_error) = self.apply_patch.stream(&line);
        let bridge_failed = bridge_error.is_some();
        let mut chunks = vec![];
        for mut line in lines {
            if let Some(rest) = line.strip_prefix(b"data:") {
                let event = trim_space(rest).to_vec();
                let kind = gj::get(&event, "type").bytes().into_owned();
                match kind.as_slice() {
                    b"response.output_item.done" => self.items.collect(&event),
                    b"response.completed" | b"response.incomplete" => {
                        // Reconstructed only after the bridge restored dispatcher children.
                        let event = self.items.patch(&event);
                        if &*gj::get(&event, "type").bytes() == b"response.completed" {
                            replay::cache_completed(&self.store, &self.scope, &event);
                        }
                        let content = line.len() - line.iter().rev().take_while(|b| matches!(b, b'\r' | b'\n')).count();
                        let ending = line[content..].to_vec();
                        line = [&b"data: "[..], &event, &ending].concat();
                    }
                    _ => {}
                }
            }
            match self.translate(&line) {
                Some(out) => chunks.extend(out),
                None => return false,
            }
        }
        self.ready.extend(chunks.into_iter().map(Ok));
        // helps.StopApplyPatchStream: the line's frames, then the 502.
        if self.translator.tool_input_failed() || bridge_failed {
            self.terminal(apply_patch_error());
            return false;
        }
        true
    }

    /// One scanned upstream line; false ends the stream.
    fn line(&mut self, line: &[u8]) -> bool {
        if line.starts_with(b"event:") {
            if let Some(pending) = self.pending.take()
                && !self.emit(pending)
            {
                return false;
            }
            self.pending = Some(line.to_vec());
            return true;
        }
        if let Some(rest) = line.strip_prefix(b"data:") {
            let event = trim_space(rest).to_vec();
            self.apply_patch.remember_dispatcher_event(&event);
            let mut event = self.restorer.restore(event);
            if !self.alias.is_empty() {
                event = response::restore_web_search_name(event, &self.alias);
            }
            let name = gj::get(&event, "type").str().into_owned();
            if self.usage.enabled() {
                self.usage
                    .response_line(Format::Codex, &response::usage_line(&event, &HTTP_USAGE_EVENTS));
                if HTTP_USAGE_EVENTS.contains(&name.as_str()) && response::codex_usage_ok(&event) {
                    self.usage_seen = true;
                }
            }
            if let Some(pending) = self.pending.take()
                && !self.emit(pending)
            {
                return false;
            }
            return self.emit([&b"data: "[..], &event].concat());
        }
        if let Some(pending) = self.pending.take()
            && !self.emit(pending)
        {
            return false;
        }
        self.emit(line.to_vec())
    }

    /// The end of the scan: a pending event line, the bridge's closing events, then the
    /// scan error or the client's final frames.
    fn end(&mut self, scan_error: Option<ExecError>) {
        if let Some(pending) = self.pending.take()
            && !self.emit(pending)
        {
            return;
        }
        let (events, finish_error) = self.apply_patch.finish_stream();
        let failed = finish_error.is_some();
        for event in events {
            match self.translate(&event) {
                Some(out) => self.ready.extend(out.into_iter().map(Ok)),
                None => return,
            }
        }
        if failed {
            return self.terminal(apply_patch_error());
        }
        if let Some(error) = scan_error {
            self.capture.error(&error);
            return self.terminal(error);
        }
        self.done = true;
        match self.translator.finish() {
            Ok(out) => self.ready.extend(out.into_iter().filter(|f| !f.is_empty()).map(Ok)),
            Err(e) => {
                let error = status_err(502, e.to_string());
                wire::publish_failure(&self.usage, &error);
                return self.ready.push_back(Err(error));
            }
        }
        // The goroutine's deferred `streamUsage.Publish`; a failure published first wins.
        if self.usage_seen {
            self.usage.publish();
        }
    }

    pub(super) fn run(self, lines: ExecStream) -> ExecStream {
        futures_util::stream::unfold((lines, self), |(mut lines, mut st)| async move {
            loop {
                if let Some(item) = st.ready.pop_front() {
                    if item.is_err() {
                        st.ready.clear();
                        st.done = true;
                    }
                    return Some((item, (lines, st)));
                }
                if st.done {
                    return None;
                }
                match fail_if_canceled(&st.usage, lines.next()).await {
                    Some(Ok(line)) => {
                        // AppendAPIResponseChunk per scanned line.
                        st.capture.line(&line);
                        st.line(&line);
                    }
                    Some(Err(error)) => st.end(Some(error)),
                    None => st.end(None),
                }
            }
        })
        .boxed()
    }
}
