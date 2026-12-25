use super::*;

#[test]
fn scan_lines_matches_bufio() {
    let lines: Vec<&[u8]> = scan_lines(b"event: a\r\ndata: 1\n\n").collect();
    assert_eq!(lines, [&b"event: a"[..], b"data: 1", b""]);
    let lines: Vec<&[u8]> = scan_lines(b"data: tail").collect();
    assert_eq!(lines, [&b"data: tail"[..]]);
    assert_eq!(scan_lines(b"").count(), 0);
    assert_eq!(scan_lines(b"\n").collect::<Vec<_>>(), [&b""[..]]);
}

struct Echo(Vec<Vec<u8>>);
impl GoStream for Echo {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        self.0.push(line.to_vec());
        Ok(vec![line.to_vec()])
    }
}

#[test]
fn a_failed_finalize_breaks_the_stream() {
    let mut s = framed(Format::OpenAI, Format::OpenAI, Box::new(Echo(vec![])), 1000);
    assert_eq!(s.event(b"data: {}\n\n").unwrap().len(), 1, "deep stack available");
    crate::xlate::FAIL_SPAWN.with(|f| f.set(true));
    assert!(s.finalize_tool_input().is_empty());
    crate::xlate::FAIL_SPAWN.with(|f| f.set(false));
    let err = s.finish().unwrap_err();
    assert!(err.0.contains("stack"), "{err}");
    assert_eq!(s.event(b"data: {}\n\n").unwrap_err(), err);
    assert!(s.finalize_tool_input().is_empty());
}

fn responses(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut framer = ResponsesFramer::default();
    let mut out = vec![];
    for c in chunks {
        out.extend(framer.write(c).into_iter().map(|b| b.to_vec()));
    }
    out.extend(framer.flush().into_iter().map(|b| b.to_vec()));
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
    assert!(framer.write(b"event: response.created\n").is_empty());
    assert_eq!(framer.write(b"data: {\"a\":1}").len(), 1);
    assert!(framer.write(b"data: {\"b\":2}").is_empty());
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

#[test]
fn openai_joined_data_payload_stays_one_line() {
    // Go scenario stream_multiline_data: the executor's joined payload keeps its newline.
    let mut s = framed(Format::OpenAI, Format::OpenAI, Box::new(Echo(vec![])), 0);
    let out = s.event(b"data: {\"id\":\"m\",\n\"choices\":[]}\n\n").unwrap();
    assert_eq!(
        out,
        [Bytes::from_static(b"data: data: {\"id\":\"m\",\n\"choices\":[]}\n\n")]
    );
    // Field lines still split; raw single lines (Kimi) pass as they are.
    let out = s.event(b"event: x\ndata: 1\n\n").unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(
        s.event(b": keep-alive").unwrap(),
        [Bytes::from_static(b"data: : keep-alive\n\n")]
    );
}

#[test]
fn events_become_scanner_lines_and_chunks_get_client_framing() {
    let mut s = framed(Format::OpenAI, Format::OpenAI, Box::new(Echo(vec![])), 0);
    let out = s.event(b"event: x\r\ndata: {}\n\n").unwrap();
    assert_eq!(
        out,
        [
            Bytes::from_static(b"data: event: x\n\n"),
            Bytes::from_static(b"data: data: {}\n\n")
        ]
    );
    // A single line (how some executors feed) is one scanner line.
    assert_eq!(
        s.event(b": keep-alive").unwrap(),
        [Bytes::from_static(b"data: : keep-alive\n\n")]
    );
    assert!(s.finish().unwrap().is_empty());
    let mut s = framed(Format::Claude, Format::OpenAI, Box::new(Echo(vec![])), 0);
    assert_eq!(
        s.event(b"event: e\ndata: 1\n\n").unwrap(),
        [Bytes::from_static(b"event: e"), Bytes::from_static(b"data: 1")]
    );
}

/// The Gemini Interactions executor (gemini_executor.go executeInteractionsStream):
/// frames end at blank or blank-looking lines, possibly across events; Interactions
/// clients get each frame with its line breaks normalized and no translator call.
#[test]
fn interactions_upstream_frames_pass_through_to_interactions_clients() {
    let mut s = framed(Format::Interactions, Format::Interactions, Box::new(Echo(vec![])), 0);
    assert_eq!(
        s.event(b"event: interaction.created\r\ndata: {\"a\":1}\r\n\r\n")
            .unwrap(),
        [Bytes::from_static(b"event: interaction.created\ndata: {\"a\":1}\n\n")]
    );
    assert!(s.event(b"data: {\"b\":2}\n").unwrap().is_empty());
    assert_eq!(
        s.event(b" \n{\"c\":3}\n\n").unwrap(),
        [
            Bytes::from_static(b"data: {\"b\":2}\n\n"),
            Bytes::from_static(b"data: {\"c\":3}\n\n")
        ]
    );
    assert!(s.event(b"\n\n").unwrap().is_empty());
    assert!(s.event(b": tail").unwrap().is_empty());
    // The pending frame is emitted at EOF; the handler prefixes non-field chunks.
    assert_eq!(s.finish().unwrap(), [Bytes::from_static(b"data: : tail\n\n")]);
}

/// Other clients get the translation of each frame's joined `data:` payload; a frame
/// whose data lines continue one JSON document translates as that document.
#[test]
fn interactions_upstream_frames_translate_their_joined_payload() {
    let ctx = crate::xlate::ResponseCtx {
        model: "m",
        original_request: b"",
        translated_request: b"",
        tool_search: false,
    };
    let mut s = (crate::xlate::pair(Format::Gemini, Format::Interactions).unwrap().stream)(&ctx);
    let text = |t: &str| {
        Bytes::from(
            format!(
                r#"data: {{"candidates":[{{"content":{{"parts":[{{"text":"{t}"}}],"role":"model"}},"index":0}}],"modelVersion":"m"}}"#
            ) + "\n\n",
        )
    };
    assert_eq!(
        s.event(b"event: step.delta\ndata: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"a\"}}\n\n")
            .unwrap(),
        [text("a")]
    );
    assert_eq!(
        s.event(b"data: {\"event_type\":\"step.delta\",\ndata:  \"delta\":{\"type\":\"text\",\"text\":\"b\"}}\n\n")
            .unwrap(),
        [text("b")]
    );
    assert!(s.event(b"event: done\ndata: [DONE]\n\n").unwrap().is_empty());
    assert!(
        s.event(b"data: {\"event_type\":\"step.delta\",\"delta\":{\"type\":\"text\",\"text\":\"c\"}}")
            .unwrap()
            .is_empty()
    );
    assert_eq!(s.finish().unwrap(), [text("c")]);
}

#[test]
fn interactions_done_frames_match_go() {
    assert!(interactions_frame_done(b" [DONE] "));
    assert!(interactions_frame_done(b"EVENT: Done\n: x"));
    assert!(interactions_frame_done(b"event: x\n data:  [DONE] "));
    assert!(!interactions_frame_done(b"event: done!"));
    assert!(!interactions_frame_done(b"data: [DONE]x"));
    assert_eq!(
        interactions_frame_payload(b"data: [DONE]\ndata:\n data: a \nid: 1"),
        b"a"
    );
    assert_eq!(interactions_frame_payload(b" {\"x\":1}\n"), b"{\"x\":1}");
}
