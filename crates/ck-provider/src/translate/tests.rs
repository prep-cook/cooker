use super::*;
use crate::exec::Caller;

fn req(stream: bool, operation: Operation) -> ExecRequest {
    ExecRequest {
        operation,
        source_format: Format::OpenAI,
        response_format: Format::OpenAI,
        requested_model: "requested".into(),
        model: "resolved".into(),
        original_body: Bytes::from_static(b"original"),
        body: Bytes::from_static(b"working"),
        stream,
        alt: None,
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: Default::default(),
        request_path: String::new(),
        headers: Default::default(),
        caller: Caller {
            principal: "fake-client-key".into(),
            source: "x-api-key",
            provider: String::new(),
        },
    }
}
fn check_context(context: &ResponseCtx<'_>) {
    assert_eq!(context.model, "resolved");
    assert_eq!(context.original_request, b"original");
    assert_eq!(context.translated_request, b"translated-before-aliases");
}
struct Translator;
impl StreamTranslator for Translator {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        if event == b"skip" {
            return Ok(Vec::new());
        }
        if event == b"bad" {
            return Err(crate::xlate::Error("malformed event".into()));
        }
        Ok(vec![Bytes::from_static(b"first"), Bytes::copy_from_slice(event)])
    }
    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(vec![Bytes::from_static(b"finished")])
    }
}
static PAIR: Pair = Pair {
    request: |_, _| unreachable!(),
    non_stream: |context, body| {
        check_context(context);
        assert_eq!(body, b"SSE-oneSSE-two");
        Ok(b"buffered translated".to_vec())
    },
    stream: |context| {
        check_context(context);
        Box::new(Translator)
    },
    count_tokens: Some(|context, body| {
        check_context(context);
        assert_eq!(body, br#"{"input_tokens":7}"#);
        Ok(b"count translated".to_vec())
    }),
};
fn stream(items: &[&'static [u8]]) -> ExecStream {
    futures_util::stream::iter(items.iter().map(|v| Ok(Bytes::from_static(v))).collect::<Vec<_>>()).boxed()
}
async fn buffered(body: ResponseBody) -> Bytes {
    match body {
        ResponseBody::Buffered(bytes) => bytes,
        ResponseBody::Stream(_) => panic!("expected buffered"),
    }
}

#[tokio::test]
async fn nonstream_buffers_sse_and_count_uses_count_transform() {
    let before_aliases = Bytes::from_static(b"translated-before-aliases");
    let result = transform(
        &PAIR,
        req(false, Operation::Generate),
        before_aliases.clone(),
        ResponseBody::Stream(stream(&[b"SSE-one", b"SSE-two"])),
        false,
    )
    .await
    .unwrap();
    assert_eq!(buffered(result).await, "buffered translated");
    let result = transform(
        &PAIR,
        req(false, Operation::CountTokens),
        before_aliases,
        ResponseBody::Buffered(Bytes::from_static(br#"{"input_tokens":7}"#)),
        false,
    )
    .await
    .unwrap();
    assert_eq!(buffered(result).await, "count translated");
}

#[tokio::test]
async fn stream_zero_many_finish_and_errors_are_terminal() {
    let body = transform(
        &PAIR,
        req(true, Operation::Generate),
        Bytes::from_static(b"translated-before-aliases"),
        ResponseBody::Stream(stream(&[b"skip", b"one"])),
        false,
    )
    .await
    .unwrap();
    let ResponseBody::Stream(result) = body else {
        panic!("expected stream")
    };
    let result: Vec<_> = result.map(Result::unwrap).collect().await;
    assert_eq!(result, ["first", "one", "finished"]);
    let pending = stream(&[b"bad"]).chain(futures_util::stream::pending()).boxed();
    let result: Vec<_> = streaming(pending, Box::new(Translator), false, Default::default())
        .collect()
        .await;
    assert_eq!(
        result.len(),
        1,
        "must never poll pending upstream or finish after a transform error"
    );
    assert!(result[0].is_err());
}

/// Holds each event as a pending frame, like Go's responsesSSEFramer.
#[derive(Default)]
struct Framer(Vec<Bytes>);
impl StreamTranslator for Framer {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        if event == b"bad" {
            return Err(crate::xlate::Error("malformed event".into()));
        }
        self.0.push(Bytes::copy_from_slice(event));
        Ok(Vec::new())
    }
    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(std::mem::take(&mut self.0))
    }
    fn flush_frames(&mut self) -> Vec<Bytes> {
        std::mem::take(&mut self.0)
    }
}

#[tokio::test]
async fn pending_frames_flush_before_a_terminal_error() {
    let failing = futures_util::stream::iter(vec![
        Ok(Bytes::from_static(b"frame")),
        Err(ExecError::local(502, FailureScope::Transport, "upstream reset")),
    ])
    .chain(futures_util::stream::pending())
    .boxed();
    let result: Vec<_> = streaming(failing, Box::<Framer>::default(), false, Default::default())
        .collect()
        .await;
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].as_ref().unwrap(), "frame");
    assert_eq!(result[1].as_ref().unwrap_err().status, 502);
    // A translator error flushes the same way.
    let result: Vec<_> = streaming(
        stream(&[b"frame", b"bad"]),
        Box::<Framer>::default(),
        false,
        Default::default(),
    )
    .collect()
    .await;
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].as_ref().unwrap(), "frame");
    assert!(result[1].is_err());
}

/// Fails apply_patch tool input on the event `patch`.
#[derive(Default)]
struct PatchFail(bool);
impl StreamTranslator for PatchFail {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        if event == b"bad" {
            return Err(crate::xlate::Error("malformed event".into()));
        }
        self.0 |= event == b"patch";
        Ok(vec![Bytes::copy_from_slice(event)])
    }
    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(Vec::new())
    }
    fn tool_input_failed(&self) -> bool {
        self.0
    }
}

/// Counts `UsageObserver::publish_failure` reports, checking Go's status and body.
#[derive(Default)]
struct Failures(std::sync::atomic::AtomicUsize);
impl crate::exec::UsageObserver for Failures {
    fn response_body(&self, _: Format, _: &[u8]) {}
    fn response_line(&self, _: Format, _: &[u8]) {}
    fn request(&self, _: Format, _: &[u8]) {}
    fn publish_failure(&self, status: u16, body: &str) {
        assert_eq!((status, body), (502, crate::xlate::APPLY_PATCH_UPSTREAM_ERROR));
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
impl Failures {
    fn sink() -> (std::sync::Arc<Self>, crate::exec::UsageSink) {
        let failures = std::sync::Arc::new(Self::default());
        (failures.clone(), crate::exec::UsageSink::new(failures))
    }
    fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Go returns these as plain 502 `statusErr`s, not request-scoped errors: the
/// conductor fails over to the next credential instead of answering the caller.
/// Only the apply_patch rejection publishes its usage as empty
/// (RecordApplyPatchStreamFailure); a transport error keeps the stream's usage.
#[tokio::test]
async fn apply_patch_and_translator_failures_are_not_request_scoped() {
    let (failures, usage) = Failures::sink();
    let pending = stream(&[b"patch"]).chain(futures_util::stream::pending()).boxed();
    let result: Vec<_> = streaming(pending, Box::<PatchFail>::default(), false, usage)
        .collect()
        .await;
    assert_eq!(result.len(), 2, "the failing event's frames, then the error");
    let error = result[1].as_ref().unwrap_err();
    assert_eq!(error.status, 502);
    assert_eq!(error.body, crate::xlate::APPLY_PATCH_UPSTREAM_ERROR);
    assert_eq!(error.scope, FailureScope::Credential);
    assert_eq!(failures.count(), 1);
    let (failures, usage) = Failures::sink();
    let result: Vec<_> = streaming(stream(&[b"bad"]), Box::<PatchFail>::default(), false, usage)
        .collect()
        .await;
    assert_eq!(result[0].as_ref().unwrap_err().scope, FailureScope::Credential);
    assert_eq!(apply_patch_error().scope, FailureScope::Credential);
    assert_eq!(failures.count(), 0);
    let (failures, usage) = Failures::sink();
    let reset = futures_util::stream::iter(vec![
        Ok(Bytes::from_static(b"frame")),
        Err(ExecError::local(502, FailureScope::Transport, "upstream reset")),
    ])
    .boxed();
    let result: Vec<_> = streaming(reset, Box::<PatchFail>::default(), false, usage)
        .collect()
        .await;
    assert_eq!(result[1].as_ref().unwrap_err().scope, FailureScope::Transport);
    assert_eq!(failures.count(), 0);
}

/// Finalizing tool input at EOF can fail too; that failure replaces the transport
/// error and publishes no tokens.
#[tokio::test]
async fn apply_patch_failure_at_eof_replaces_transport_error() {
    #[derive(Default)]
    struct FailsAtEnd(bool);
    impl StreamTranslator for FailsAtEnd {
        fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
            Ok(vec![Bytes::copy_from_slice(event)])
        }
        fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
            Ok(Vec::new())
        }
        fn finalize_tool_input(&mut self) -> Vec<Bytes> {
            self.0 = true;
            vec![Bytes::from_static(b"finalized")]
        }
        fn tool_input_failed(&self) -> bool {
            self.0
        }
    }
    let (failures, usage) = Failures::sink();
    let reset = futures_util::stream::iter(vec![
        Ok(Bytes::from_static(b"frame")),
        Err(ExecError::local(502, FailureScope::Transport, "upstream reset")),
    ])
    .boxed();
    let result: Vec<_> = streaming(reset, Box::<FailsAtEnd>::default(), false, usage)
        .collect()
        .await;
    assert_eq!(result.len(), 3);
    assert_eq!(result[1].as_ref().unwrap(), "finalized");
    let error = result[2].as_ref().unwrap_err();
    assert_eq!(error.body, crate::xlate::APPLY_PATCH_UPSTREAM_ERROR);
    assert_eq!(error.scope, FailureScope::Credential);
    assert_eq!(failures.count(), 1);
}

#[tokio::test]
async fn nonstream_apply_patch_rejection_publishes_no_tokens() {
    static REJECTS: Pair = Pair {
        request: |_, _| unreachable!(),
        non_stream: |_, _| Ok(Vec::new()),
        stream: |_| unreachable!(),
        count_tokens: None,
    };
    let (failures, usage) = Failures::sink();
    let mut request = req(false, Operation::Generate);
    request.usage = usage;
    let error = transform(
        &REJECTS,
        request,
        Bytes::new(),
        ResponseBody::Buffered(Bytes::from_static(b"{}")),
        false,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.status, 502);
    assert_eq!(error.scope, FailureScope::Credential);
    assert_eq!(failures.count(), 1);
}

#[test]
fn a_refused_baseline_alone_does_not_refuse_the_request() {
    let mut req = req(false, Operation::Generate);
    req.original_body = Bytes::from_static(
        br#"{"model":"m","messages":[{"role":"user","content":[{"type":"file","file":{"file_id":"file-absent"}}]}]}"#,
    );
    req.body = Bytes::from_static(br#"{"model":"m","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#);
    let codex = Default::default();
    let translated = request(&req, codex, "m", false, false).unwrap();
    assert_eq!(
        original(&req, &translated, codex, "m", false, false).unwrap(),
        translated
    );
    // The working payload's refusal still counts.
    std::mem::swap(&mut req.body, &mut req.original_body);
    assert!(request(&req, codex, "m", false, false).is_err());
}

#[test]
fn native_identity_keeps_request_bytes_and_rewrites_only_a_different_model() {
    let mut request = req(false, Operation::Generate);
    request.source_format = Format::Claude;
    request.body = Bytes::from_static(br#"{  "model" : "claude", "messages": [] }"#);
    assert_eq!(
        super::request(&request, Default::default(), "claude", false, false).unwrap(),
        request.body
    );
    assert_eq!(
        super::request(&request, Default::default(), "claude-base", false, false).unwrap(),
        br#"{  "model" : "claude-base", "messages": [] }"#.as_slice()
    );
}
