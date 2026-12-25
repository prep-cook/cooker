//! The state and life cycle of a translated stream.

use super::*;

/// A tool call slot opened by the stream (`devinActiveToolSlot`).
#[derive(Clone)]
pub(super) struct Slot {
    pub(super) step: i64,
    pub(super) id: Vec<u8>,
    pub(super) name: Vec<u8>,
    pub(super) deferred: Option<(Vec<u8>, bool)>,
}

/// Work deferred while a thought step is open (`pendingActions`).
pub(super) enum Pending {
    Content(Vec<u8>),
    Tool(ToolCallDelta),
}

/// `streamDevinFrames`: the Connect frame stream as Interactions events, translated for
/// the client.
pub(super) struct DevinStream {
    pub(super) reader: Option<FrameReader>,
    pub(super) model: String,
    pub(super) response_format: Format,
    pub(super) contract: bool,
    pub(super) translator: Option<Box<dyn StreamTranslator>>,
    pub(super) claude: ClaudeInputTokens,
    pub(super) out: VecDeque<Result<Bytes, ExecError>>,
    pub(super) interaction_id: String,
    pub(super) step_index: i64,
    pub(super) thought_started: bool,
    pub(super) content_started: bool,
    pub(super) slots: BTreeMap<i64, Slot>,
    pub(super) deferred_tool_bytes: usize,
    pub(super) by_id: HashMap<Vec<u8>, i64>,
    pub(super) active: Option<i64>,
    pub(super) tool_calls: usize,
    pub(super) thinking_buf: Utf8Split,
    pub(super) content_buf: Utf8Split,
    pub(super) usage: Option<Usage>,
    pub(super) thought_step: i64,
    pub(super) stop_reason: u64,
    pub(super) pending: Vec<Pending>,
    pub(super) post_tool: Vec<Vec<u8>>,
    pub(super) created_sent: bool,
    pub(super) translation_failed: bool,
    pub(super) ended: bool,
    pub(super) usage_sink: crate::exec::UsageSink,
    /// Request logging (Go's `AppendAPIResponseChunk` and `RecordAPIResponseError`).
    pub(super) capture: crate::exec::CaptureSink,
    /// What Go's end-of-stream summary reports: frames read, thinking, content and the
    /// signature as received.
    pub(super) summary: ResponseLog,
    /// Response logging was on when the stream started: only then are thinking, content
    /// and the signature copied into `summary`, which would otherwise hold the whole
    /// response for nothing.
    // ponytail: decided once per stream, so turning request-log on mid-stream logs no
    // summary (Go always buffers it); upgrade by re-checking per frame and marking a
    // partial summary.
    pub(super) log_summary: bool,
    /// No interactions event has been logged yet.
    pub(super) first_logged_event: bool,
}

/// `{"event_type":"step.stop","index":N}`.
pub(super) fn stop_event(index: i64) -> Vec<u8> {
    let mut e = br#"{"event_type":"step.stop","index":0}"#.to_vec();
    gj::set_int(&mut e, "index", index);
    e
}

pub(super) fn start_event(index: i64, step: &[u8]) -> Vec<u8> {
    let mut e = br#"{"event_type":"step.start","index":0,"step":{}}"#.to_vec();
    gj::set_int(&mut e, "index", index);
    gj::set_raw(&mut e, "step", step);
    e
}

pub(super) fn tool_start_event(index: i64, name: &[u8], id: &[u8]) -> Vec<u8> {
    let mut e = br#"{"event_type":"step.start","index":0,"step":{"type":"function_call","name":"","id":"","call_id":"","arguments":{}}}"#.to_vec();
    gj::set_int(&mut e, "index", index);
    gj::set_str(&mut e, "step.name", name);
    gj::set_str(&mut e, "step.id", id);
    gj::set_str(&mut e, "step.call_id", id);
    e
}

pub(super) fn arguments_event(index: i64, args: &[u8], invalid: bool) -> Vec<u8> {
    let mut delta =
        br#"{"event_type":"step.delta","index":0,"delta":{"type":"arguments_delta","arguments":""}}"#.to_vec();
    gj::set_int(&mut delta, "index", index);
    gj::set_str_no_html(&mut delta, "delta.arguments", args);
    if invalid {
        gj::set_bool(&mut delta, "delta.invalid_json_str", true);
    }
    delta
}

pub(super) fn text_delta_event(index: i64, text: &[u8]) -> Vec<u8> {
    let mut e = br#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":""}}"#.to_vec();
    gj::set_int(&mut e, "index", index);
    gj::set_str(&mut e, "delta.text", text);
    e
}

impl DevinStream {
    pub(super) fn new(
        model: String,
        response_format: Format,
        translator: Option<Box<dyn StreamTranslator>>,
        claude: ClaudeInputTokens,
        reader: FrameReader,
        usage_sink: crate::exec::UsageSink,
        capture: crate::exec::CaptureSink,
    ) -> Self {
        // Go's Devin reporter takes the response model only from upstream usage frames
        // (`response_model`); reporting this neutral line marks the record as
        // executor-fed, so the server never falls back to the client-format frames,
        // which carry the client's model.
        usage_sink.response_line(Format::Interactions, b"{}");
        Self {
            reader: Some(reader),
            model,
            response_format,
            contract: false,
            translator,
            claude,
            out: VecDeque::new(),
            interaction_id: interaction_id(),
            step_index: 0,
            thought_started: false,
            content_started: false,
            slots: BTreeMap::new(),
            deferred_tool_bytes: 0,
            by_id: HashMap::new(),
            active: None,
            tool_calls: 0,
            thinking_buf: Utf8Split::default(),
            content_buf: Utf8Split::default(),
            usage: None,
            thought_step: -1,
            stop_reason: 0,
            pending: Vec::new(),
            post_tool: Vec::new(),
            created_sent: false,
            translation_failed: false,
            ended: false,
            usage_sink,
            log_summary: capture.logs_responses(),
            capture,
            summary: ResponseLog {
                status: "completed".into(),
                ..ResponseLog::default()
            },
            first_logged_event: true,
        }
    }

    pub(super) fn run(self) -> ExecStream {
        futures_util::stream::unfold(self, |mut st| async move {
            loop {
                if let Some(item) = st.out.pop_front() {
                    return Some((item, st));
                }
                if st.ended {
                    return None;
                }
                st.step().await;
            }
        })
        .boxed()
    }

    /// Ends the stream with `error` after any client frames still pending.
    pub(super) fn fail(&mut self, error: ExecError) {
        self.ended = true;
        if let Some(t) = self.translator.as_mut() {
            self.out.extend(t.flush_frames().into_iter().map(Ok));
        }
        self.out.push_back(Err(error));
    }

    /// Client chunks for one translated batch: Responses usage details and the Claude
    /// input-token estimate, unless the translator rejected apply_patch input
    /// (`TranslateStreamWithClaudeInputTokens`).
    pub(super) fn deliver(&mut self, mut chunks: Vec<Bytes>) {
        let failed = self.translator.as_ref().is_some_and(|t| t.tool_input_failed());
        if !failed {
            if self.response_format == Format::OpenAIResponse {
                for c in &mut chunks {
                    *c = Bytes::from(ensure_responses_usage_details(c));
                }
            }
            self.claude.apply(&mut chunks);
        }
        self.out.extend(chunks.into_iter().map(Ok));
    }

    /// An EOS trailer carrying an error: open steps close, `response.failed`, then the
    /// mapped HTTP error.
    pub(super) fn trailer_error(&mut self, code: u16, message: String) {
        self.reader = None;
        if self.end_apply_patch() {
            return;
        }
        self.close_open_steps();
        if self.translation_failed || self.ended {
            self.ended = true;
            return;
        }
        // Go: reporter.PublishFailure(errTrailer), a plain error: no status.
        self.usage_sink.publish_failure(0, &message);
        tracing::warn!("devin executor: trailer error ({code}): {message}");
        self.capture.record(crate::exec::CaptureEvent::ResponseError(&message));
        let mut failed = br#"{"event_type":"response.failed","error":{"message":"","code":""}}"#.to_vec();
        gj::set_str(&mut failed, "error.message", &message);
        gj::set_str(&mut failed, "error.code", code.to_string());
        let _ = self.emit(failed);
        if !self.ended {
            self.fail(status_error(code, message));
        }
    }

    /// The end of the frame stream: EOS (`saw_eos`), EOF, or a read error.
    pub(super) fn finish(&mut self, read_error: Option<String>, saw_eos: bool) {
        self.reader = None;
        if (!saw_eos || read_error.is_some()) && self.end_apply_patch() {
            return;
        }
        self.close_open_steps();
        if self.translation_failed || self.ended {
            self.ended = true;
            return;
        }
        if read_error.is_some() || !saw_eos {
            return self.fail_incomplete(read_error);
        }
        let completed = self.completed_event();
        if !self.emit_completed(completed) {
            return;
        }
        self.capture_summary();
        self.ended = true;
        self.send_done();
    }

    /// A read error, or else a missing EOS: `response.failed`, then the plain error.
    fn fail_incomplete(&mut self, read_error: Option<String>) {
        // A read error or a missing EOS returns without publishing: Go's deferred
        // EnsurePublished records a success without usage, not the stream error.
        self.usage_sink.publish();
        if let Some(message) = read_error {
            self.capture.record(crate::exec::CaptureEvent::ResponseError(&message));
            let mut failed =
                br#"{"event_type":"response.failed","error":{"message":"","code":"stream_read_error"}}"#.to_vec();
            gj::set_str(&mut failed, "error.message", &message);
            let _ = self.emit(failed);
            if !self.ended {
                self.fail(plain_error(message));
            }
            return;
        }
        const TRUNCATED: &str = "devin stream terminated prematurely before EOS trailer";
        self.capture.record(crate::exec::CaptureEvent::ResponseError(TRUNCATED));
        let failed = br#"{"event_type":"response.failed","error":{"message":"devin stream terminated prematurely before EOS trailer","code":"stream_truncated"}}"#.to_vec();
        let _ = self.emit(failed);
        if !self.ended {
            self.fail(plain_error(TRUNCATED));
        }
    }

    fn completed_event(&self) -> Vec<u8> {
        let (status, finish_reason) = completion_status(self.stop_reason);
        let mut completed = br#"{"event_type":"interaction.completed","interaction":{"id":"","model":"","status":"completed","usage":{"total_input_tokens":0,"total_output_tokens":0,"total_cached_tokens":0}}}"#.to_vec();
        gj::set_str(&mut completed, "interaction.id", &self.interaction_id);
        gj::set_str(&mut completed, "interaction.model", &self.model);
        gj::set_str(&mut completed, "interaction.status", status);
        if !finish_reason.is_empty() {
            gj::set_str(&mut completed, "interaction.finish_reason", finish_reason);
        }
        if let Some(u) = self.usage.as_ref() {
            set_usage(&mut completed, "interaction.usage", u);
            if self.contract {
                gj::delete(&mut completed, "interaction.usage.total_tokens");
            }
        } else if self.contract {
            gj::delete(&mut completed, "interaction.usage");
        }
        completed
    }

    /// Sends the completed event and reports its usage; false once the stream stopped.
    fn emit_completed(&mut self, completed: Vec<u8>) -> bool {
        let reported = self
            .usage_sink
            .enabled()
            .then(|| usage_payload(&completed, "interaction.model"));
        if !self.emit(completed) {
            self.ended = true;
            return false;
        }
        // Go publishes ParseInteractionsStreamUsage(completed event) once it is sent.
        if let Some(payload) = reported {
            self.usage_sink.response_line(Format::Interactions, &payload);
        }
        true
    }

    /// Go's response summary: the signature as received (not reformatted), no tool calls.
    fn capture_summary(&mut self) {
        if self.log_summary && (self.usage.is_some() || !self.summary.signature.is_empty()) {
            let summary = ResponseLog {
                usage: self.usage.clone(),
                ..std::mem::take(&mut self.summary)
            };
            let mut chunk = b"\n=== DEVIN UPSTREAM RESPONSE SUMMARY ===\n".to_vec();
            chunk.extend_from_slice(&summary.marshal_indent());
            chunk.push(b'\n');
            capture_chunk(&self.capture, &chunk);
        }
    }

    fn send_done(&mut self) {
        if self.response_format == Format::Interactions {
            self.out.push_back(Ok(Bytes::from_static(b"data: [DONE]\n\n")));
            return;
        }
        // The synthetic [DONE] goes through the translator like an event.
        let Some(t) = self.translator.as_mut() else {
            return;
        };
        if let Ok(chunks) = t.event(b"[DONE]\n\n") {
            self.deliver(chunks);
        }
        if let Some(t) = self.translator.as_mut()
            && let Ok(chunks) = t.finish()
        {
            self.out.extend(chunks.into_iter().map(Ok));
        }
    }
}
