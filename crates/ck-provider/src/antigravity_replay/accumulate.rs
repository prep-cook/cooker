//! Collecting replay items from a response.

use super::*;

// ---------------------------------------------------------------------------------------
// Response accumulation

struct Pending {
    pub(super) signature: Vec<u8>,
    pub(super) kind: &'static str,
}

/// Collects one answer's signatures and native calls on top of the request's own
/// (`antigravityReasoningReplayAccumulator`); `commit` publishes them when the answer
/// finished.
pub(crate) struct Accumulator {
    pub(super) scope: Scope,
    context_hash: String,
    pub(super) items: Vec<Vec<u8>>,
    seen_calls: HashSet<Vec<u8>>,
    seen_signatures: HashSet<Vec<u8>>,
    segment_occurrences: HashMap<String, i64>,
    call_occurrences: HashMap<Vec<u8>, i64>,
    content_index: i64,
    next_part: i64,
    visible: Vec<u8>,
    pub(super) thought: Vec<u8>,
    visible_part: i64,
    thought_part: i64,
    last_kind: &'static str,
    pending: Vec<Pending>,
    item_bytes: usize,
    pub(super) overflow: bool,
    pub(super) terminal: bool,
}

impl Accumulator {
    /// `newAntigravityReasoningReplayAccumulator` for the payload sent upstream.
    pub(crate) fn new(scope: &Scope, request: &[u8]) -> Option<Self> {
        if !scope.valid() {
            return None;
        }
        let index = Index::new(request);
        let (content_index, base_part) = index.pending_model_content();
        let items = index.items_from_request().unwrap_or_default();
        let seen_signatures = items
            .iter()
            .map(|item| field(&gj::parse(item), "thoughtSignature"))
            .filter(|signature| !signature.is_empty())
            .collect();
        let item_bytes = items.iter().map(Vec::len).sum();
        let mut segment_occurrences = HashMap::new();
        let mut call_occurrences = HashMap::new();
        if let Some(content) = usize::try_from(content_index)
            .ok()
            .and_then(|ci| index.contents.get(ci))
        {
            for part in &content.parts {
                let call = part.get("functionCall");
                if call.exists() {
                    let key = call_key(&call.get("name").bytes(), call.get("args").raw(), b"");
                    if !key.is_empty() {
                        *call_occurrences.entry(key).or_insert(0) += 1;
                    }
                    continue;
                }
                let (kind, hash) = fingerprint(part);
                if !hash.is_empty() {
                    *segment_occurrences.entry(format!("{kind}\x00{hash}")).or_insert(0) += 1;
                }
            }
        }
        Some(Accumulator {
            scope: scope.clone(),
            context_hash: index.context(content_index),
            overflow: items.len() > MAX_REPLAY_ITEMS || item_bytes > MAX_REPLAY_BYTES,
            items,
            seen_calls: HashSet::new(),
            seen_signatures,
            segment_occurrences,
            call_occurrences,
            content_index,
            next_part: base_part,
            visible: vec![],
            thought: vec![],
            visible_part: -1,
            thought_part: -1,
            last_kind: "",
            pending: vec![],
            item_bytes,
            terminal: false,
        })
    }

    fn append(&mut self, item: Vec<u8>) {
        if item.is_empty() || self.overflow {
            return;
        }
        if self.items.len() + 1 > MAX_REPLAY_ITEMS || self.item_bytes + item.len() > MAX_REPLAY_BYTES {
            self.overflow = true;
            return;
        }
        self.item_bytes += item.len();
        self.items.push(item);
    }

    /// `attachDetachedSignatureToLastFunctionCall`.
    fn attach_to_last_call(&mut self, signature: &[u8]) {
        if signature.is_empty() {
            return;
        }
        for i in (0..self.items.len()).rev() {
            let updated = {
                let item = gj::parse(&self.items[i]);
                if *item.get("type").bytes() != *b"function_call_part" {
                    continue;
                }
                if !field(&item, "thoughtSignature").is_empty() {
                    return;
                }
                let mut updated = self.items[i].clone();
                if !gj::set_str(&mut updated, "thoughtSignature", signature) {
                    return;
                }
                updated
            };
            let bytes = self.item_bytes - self.items[i].len() + updated.len();
            if bytes > MAX_REPLAY_BYTES {
                self.overflow = true;
                return;
            }
            self.items[i] = updated;
            self.item_bytes = bytes;
            return;
        }
    }

    /// `ObserveSSELine`.
    pub(crate) fn observe_sse_line(&mut self, line: &[u8]) {
        if let Some(payload) = crate::gemini_stream::json_payload(line) {
            self.observe(payload);
        }
    }

    /// `observeResponsePayload`: one generate answer or stream payload.
    pub(crate) fn observe(&mut self, payload: &[u8]) {
        if !trim_space(&gj::get(payload, "response.candidates.0.finishReason").bytes()).is_empty() {
            self.terminal = true;
        }
        let parts = gj::get(payload, "response.candidates.0.content.parts");
        if !parts.is_array() {
            return;
        }
        parts.each(|_, part| {
            self.observe_part(&part);
            true
        });
    }

    fn observe_part(&mut self, part: &Res<'_>) {
        let pi = self.next_part;
        self.next_part += 1;
        let mut signature = ag::native_part_signature(part);
        if !has_native_signature(&signature) {
            signature.clear();
        }
        if sig::is_server_tool_part(part) {
            self.server_tool_boundary(signature);
            return;
        }
        let call = part.get("functionCall");
        if call.exists() {
            self.observe_call(&call, pi, signature);
            return;
        }

        let mut kind: &'static str = if part.get("thought").bool() { "thought" } else { "" };
        let text = part.get("text");
        let text_bytes = text.bytes();
        let semantic = text.exists() && !text_bytes.is_empty();
        let signature_only = !signature.is_empty() && !semantic;
        if signature_only && kind != "thought" && self.last_kind == "server_tool" {
            self.seen_signatures.insert(signature);
            return;
        }
        if signature_only && self.last_kind == "function_call" {
            if !self.seen_signatures.contains(&signature) {
                self.attach_to_last_call(&signature);
                self.seen_signatures.insert(signature);
            }
            return;
        }
        if semantic {
            if kind != "thought" {
                kind = "text";
            }
            self.collect_text(kind, &text_bytes, pi, &signature);
        }
        let mut accepted = false;
        if !signature.is_empty() && !self.seen_signatures.contains(&signature) {
            if kind.is_empty() {
                kind = self.last_kind;
            }
            let unmatched_carrier = signature_only
                && self.last_kind == kind
                && ((kind == "text" && self.visible.is_empty()) || (kind == "thought" && self.thought.is_empty()));
            if !unmatched_carrier {
                if self.pending.len() + self.items.len() + 1 > MAX_REPLAY_ITEMS
                    || self.item_bytes + signature.len() > MAX_REPLAY_BYTES
                {
                    self.overflow = true;
                } else {
                    self.pending.push(Pending {
                        signature: signature.clone(),
                        kind,
                    });
                    accepted = true;
                }
            }
            self.seen_signatures.insert(signature);
        }
        if accepted && (signature_only || semantic) {
            match kind {
                "text" if !self.visible.is_empty() => self.flush("text"),
                "thought" if !self.thought.is_empty() => self.flush("thought"),
                _ => {}
            }
        }
    }

    fn server_tool_boundary(&mut self, signature: Vec<u8>) {
        // Bind the leading signature before discarding carriers that cannot cross the tool boundary.
        if ((self.last_kind == "text" && !self.visible.is_empty())
            || (self.last_kind == "thought" && !self.thought.is_empty()))
            && let Some(pending) = self.pending.iter_mut().rfind(|p| p.kind.is_empty())
        {
            pending.kind = self.last_kind;
        }
        self.flush("thought");
        self.flush("text");
        for pending in self.pending.drain(..) {
            self.seen_signatures.remove(&pending.signature);
        }
        if !signature.is_empty() {
            self.seen_signatures.insert(signature);
        }
        self.last_kind = "server_tool";
    }

    fn observe_call(&mut self, call: &Res<'_>, pi: i64, mut signature: Vec<u8>) {
        if matches!(self.last_kind, "text" | "thought") {
            self.flush(self.last_kind);
        }
        if signature.is_empty() {
            if let Some(i) = self.pending.iter().rposition(|p| p.kind.is_empty()) {
                signature = self.pending.remove(i).signature;
            }
        } else {
            self.pending.retain(|p| !p.kind.is_empty());
        }
        if let Some(key) = tool_call_key(call) {
            let dedupe = if signature.is_empty() {
                [&key[..], format!("\x00part:{pi}").as_bytes()].concat()
            } else {
                [&key[..], b"\x00", &signature].concat()
            };
            if !self.seen_calls.insert(dedupe) {
                return;
            }
        }
        let key = call_key(&call.get("name").bytes(), call.get("args").raw(), b"");
        let occurrence = self.call_occurrences.get(&key).copied().unwrap_or(0);
        if !key.is_empty() {
            self.call_occurrences.insert(key, occurrence + 1);
        }
        if let Some(item) = call_item(self.content_index, pi, occurrence, call, &signature) {
            let item = with_context_hash(item, &self.context_hash);
            self.append(item);
            if !signature.is_empty() {
                self.seen_signatures.insert(signature);
            }
        }
        self.last_kind = "function_call";
    }

    fn collect_text(&mut self, kind: &'static str, text: &[u8], pi: i64, signature: &[u8]) {
        if !signature.is_empty() {
            let (visible_empty, thought_empty) = (self.visible.is_empty(), self.thought.is_empty());
            let mut kept = vec![];
            for pending in std::mem::take(&mut self.pending) {
                // A signature still waiting for text of this kind binds to this part.
                let unbound = if pending.kind == kind {
                    (kind == "text" && visible_empty) || (kind == "thought" && thought_empty)
                } else {
                    pending.kind.is_empty()
                };
                if unbound {
                    if pending.signature == signature {
                        self.seen_signatures.remove(signature);
                    }
                    continue;
                }
                kept.push(pending);
            }
            self.pending = kept;
            if self.pending.iter().any(|p| p.kind == kind && p.signature != signature) {
                self.flush(kind);
            }
        }
        if matches!(self.last_kind, "text" | "thought") && self.last_kind != kind {
            self.flush(self.last_kind);
        }
        if kind == "thought" {
            if self.thought.is_empty() {
                self.thought_part = pi;
            }
            self.thought.extend_from_slice(text);
        } else {
            if self.visible.is_empty() {
                self.visible_part = pi;
            }
            self.visible.extend_from_slice(text);
        }
        self.last_kind = kind;
    }

    /// `flushPendingThoughtSignaturesForKind`: pending signatures of `kind` become items
    /// pinned to the text segment collected so far, which then starts over.
    fn flush(&mut self, kind: &'static str) {
        if kind != "text" && kind != "thought" {
            return;
        }
        let (text, part) = if kind == "thought" {
            (std::mem::take(&mut self.thought), self.thought_part)
        } else {
            (std::mem::take(&mut self.visible), self.visible_part)
        };
        let mut hash = String::new();
        let mut occurrence = 0;
        if !text.is_empty() {
            hash = text_hash(kind, &text);
            let count = self.segment_occurrences.entry(format!("{kind}\x00{hash}")).or_insert(0);
            occurrence = *count;
            *count += 1;
        }
        for pending in std::mem::take(&mut self.pending) {
            if pending.kind != kind || hash.is_empty() {
                self.pending.push(pending);
                continue;
            }
            let mut item = signature_item(self.content_index, part, &pending.signature, kind, &hash);
            if !gj::set_int(&mut item, "targetOccurrence", occurrence) {
                item.clear();
            }
            let item = with_context_hash(item, &self.context_hash);
            self.append(item);
        }
        if kind == "thought" {
            self.thought_part = -1;
        } else {
            self.visible_part = -1;
        }
    }

    /// `appendPendingThoughtSignatures`: unbound signatures go to the last text segment.
    pub(super) fn flush_all(&mut self) {
        let (last, visible, thought) = (self.last_kind, !self.visible.is_empty(), !self.thought.is_empty());
        for pending in self.pending.iter_mut().filter(|p| p.kind.is_empty()) {
            pending.kind = match () {
                _ if last == "text" && visible => "text",
                _ if last == "thought" && thought => "thought",
                _ if visible => "text",
                _ if thought => "thought",
                _ => "",
            };
        }
        self.flush("thought");
        self.flush("text");
        self.pending.clear();
    }

    /// `Commit`: a finished answer replaces the ledger entry (unless a newer request
    /// changed it); an unfinished one leaves it; an empty or oversized one clears it.
    pub(crate) fn commit(mut self) {
        if !self.scope.valid() || !self.terminal {
            return;
        }
        if !self.overflow {
            self.flush_all();
        }
        if self.overflow || self.items.is_empty() {
            self.scope.clear();
            return;
        }
        let scope = &self.scope;
        if cache::replay_replace_if_unchanged(&scope.model, &scope.session, &scope.snapshot, &self.items).is_err() {
            scope.clear();
        }
    }
}

/// A stream's upstream lines observed by `accumulator`, which the returned
/// [`StreamCommit`] commits.
pub(crate) fn observe_stream(lines: ExecStream, accumulator: Accumulator) -> (ExecStream, StreamCommit) {
    let shared = Arc::new(Mutex::new(Some(accumulator)));
    let observer = shared.clone();
    let lines = lines
        .inspect(move |item| {
            if let Ok(line) = item
                && let Some(accumulator) = observer.lock().unwrap_or_else(PoisonError::into_inner).as_mut()
            {
                accumulator.observe_sse_line(line);
            }
        })
        .boxed();
    (
        lines,
        StreamCommit {
            accumulator: shared,
            terminal: false,
            failed: false,
        },
    )
}

/// The commit half of `observe_stream`, Go's `commitReplay`: the client stream commits
/// at a clean end, before the synthetic tail goes out. Once a terminal chunk went out
/// (Go a4acc9f7's `terminalDelivered`), dropping it commits too, whether the client went
/// away or an error ended the stream. An apply_patch translation failure never commits.
pub(crate) struct StreamCommit {
    accumulator: Arc<Mutex<Option<Accumulator>>>,
    /// A terminal chunk went out.
    pub(crate) terminal: bool,
    /// The apply_patch translation failed (Go's `ApplyPatchTranslationError`).
    pub(crate) failed: bool,
}

impl StreamCommit {
    /// Commits once, unless the translation failed; `Accumulator::commit` itself skips a
    /// stream whose upstream sent no finish reason.
    pub(crate) fn commit(&mut self) {
        if self.failed {
            return;
        }
        if let Some(accumulator) = self.accumulator.lock().unwrap_or_else(PoisonError::into_inner).take() {
            accumulator.commit();
        }
    }

    /// Go c997cbb5: a Responses client's `response.completed` commits at once when the
    /// upstream already sent its finish reason, so later payloads stay out of the ledger.
    pub(crate) fn commit_if_terminal(&mut self) {
        if self.failed {
            return;
        }
        let mut slot = self.accumulator.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|a| a.terminal)
            && let Some(accumulator) = slot.take()
        {
            accumulator.commit();
        }
    }
}

impl Drop for StreamCommit {
    fn drop(&mut self) {
        if self.terminal {
            self.commit();
        }
    }
}
