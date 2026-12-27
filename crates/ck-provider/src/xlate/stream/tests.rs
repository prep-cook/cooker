use super::*;

struct Echo;
impl GoStream for Echo {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        Ok(vec![line.to_vec()])
    }
}

#[test]
fn a_failed_finalize_breaks_the_stream() {
    let mut s = framed(Format::OpenAI, Box::new(Echo), 1000);
    assert_eq!(s.event(b"{}").unwrap().len(), 1, "deep stack available");
    crate::xlate::FAIL_SPAWN.with(|f| f.set(true));
    assert!(s.finalize_tool_input().is_empty());
    crate::xlate::FAIL_SPAWN.with(|f| f.set(false));
    let err = s.finish().unwrap_err();
    assert!(err.0.contains("stack"), "{err}");
    assert_eq!(s.event(b"{}").unwrap_err(), err);
    assert!(s.finalize_tool_input().is_empty());
}

/// A payload with a line break is one translator call, framed for its client.
#[test]
fn an_event_is_one_translator_call() {
    let event = b"{\"id\":\"m\",\n\"choices\":[]}";
    let mut chat = framed(Format::OpenAI, Box::new(Echo), 0);
    assert_eq!(
        chat.event(event).unwrap(),
        [Bytes::from_static(b"data: {\"id\":\"m\",\n\"choices\":[]}\n\n")]
    );
    let mut claude = framed(Format::Claude, Box::new(Echo), 0);
    assert_eq!(claude.event(event).unwrap(), [Bytes::from_static(event)]);
}

fn responses(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut framer = ResponsesFramer::default();
    let mut out = vec![];
    for c in chunks {
        framer.write_into(c, &mut out);
    }
    framer.flush_into(&mut out);
    out
}

/// Chunks and frames recorded from Go's responsesSSEFramer (the Kimi device fixtures
/// responses-stream-clamp and responses-stream-data-only-frames).
#[test]
fn responses_framer_matches_recorded_go_frames() {
    let clamp: [&[u8]; 9] = [
        b"event: response.created\n",
        b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\"}}\n",
        b"\n",
        b"event: response.output_text.delta\n",
        b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n",
        b"\n",
        b"event: response.completed\n",
        b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\"}}\n",
        b"\n",
    ];
    assert_eq!(
        responses(&clamp),
        vec![
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\"}}\n\n"
                .to_vec(),
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n"
                .to_vec(),
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\"}}\n\n"
                .to_vec(),
        ]
    );
    // Data-only events stay separate frames; the invalid tail is dropped on flush.
    let data_only: [&[u8]; 6] = [
        b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n",
        b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"b\"}\n",
        b"\n",
        b"data: [DONE]\n",
        b": keep\n",
        b"data: {\"type\":\n",
    ];
    assert_eq!(
        responses(&data_only),
        vec![
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n\n".to_vec(),
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"b\"}\n\n".to_vec(),
            b"data: [DONE]\n: keep\n\n".to_vec(),
        ]
    );
    // Flushing before a terminal error emits a valid pending frame exactly once.
    let mut framer = ResponsesFramer::default();
    let mut write = |chunk: &[u8]| {
        let mut out = vec![];
        framer.write_into(chunk, &mut out);
        out.len()
    };
    assert_eq!(write(b"event: response.created\n"), 0);
    assert_eq!(write(b"data: {\"a\":1}"), 1);
    assert_eq!(write(b"data: {\"b\":2}"), 0);
    assert_eq!(framer.flush(), vec![Bytes::from_static(b"data: {\"b\":2}\n\n")]);
    assert!(framer.flush().is_empty());
}

#[test]
fn responses_framer_matches_go_joining() {
    assert_eq!(
        responses(&[b"event: a", b"data: {}", b""]),
        [b"event: a\ndata: {}\n\n".to_vec()]
    );
    assert_eq!(
        responses(&[b"event: a\ndata: 1\n\nevent: b\ndata: 2\n\n"]),
        [b"event: a\ndata: 1\n\n".to_vec(), b"event: b\ndata: 2\n\n".to_vec()]
    );
    // A valid data-only frame closes before the next data line.
    assert_eq!(
        responses(&[b"data: {}", b"data: []"]),
        [b"data: {}\n\n".to_vec(), b"data: []\n\n".to_vec()]
    );
    // An event line waits for its data, even across upstream events.
    assert_eq!(
        responses(&[b"event: x", b"", b"data: {}"]),
        [b"event: x\ndata: {}\n\n".to_vec()]
    );
    // An event without data is dropped at flush; blank input emits nothing.
    assert!(responses(&[b"event: lonely"]).is_empty());
    assert!(responses(&[b"", b"  "]).is_empty());
    assert_eq!(responses(&[b"data: x\r\n"]), Vec::<Vec<u8>>::new());
    assert_eq!(responses(&[b"data: [DONE]"]), [b"data: [DONE]\n\n".to_vec()]);
}
