use super::*;

const SERVER_EVENTS: [&str; 59] = [
    "error",
    "session.created",
    "session.updated",
    "transcription_session.created",
    "transcription_session.updated",
    "conversation.created",
    "conversation.item.created",
    "conversation.item.added",
    "conversation.item.done",
    "conversation.item.retrieved",
    "conversation.item.input_audio_transcription.completed",
    "conversation.item.input_audio_transcription.delta",
    "conversation.item.input_audio_transcription.segment",
    "conversation.item.input_audio_transcription.failed",
    "conversation.item.truncated",
    "conversation.item.deleted",
    "input_audio_buffer.committed",
    "input_audio_buffer.cleared",
    "input_audio_buffer.speech_started",
    "input_audio_buffer.speech_stopped",
    "input_audio_buffer.timeout_triggered",
    "input_audio_buffer.dtmf_event_received",
    "output_audio_buffer.started",
    "output_audio_buffer.stopped",
    "output_audio_buffer.cleared",
    "response.created",
    "response.done",
    "response.output_item.added",
    "response.output_item.done",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.output_audio_transcript.delta",
    "response.output_audio_transcript.done",
    "response.output_audio.delta",
    "response.output_audio.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.mcp_call_arguments.delta",
    "response.mcp_call_arguments.done",
    "response.mcp_call.in_progress",
    "response.mcp_call.completed",
    "response.mcp_call.failed",
    "mcp_list_tools.in_progress",
    "mcp_list_tools.completed",
    "mcp_list_tools.failed",
    "rate_limits.updated",
    "response.text.delta",
    "response.text.done",
    "response.audio_transcript.delta",
    "response.audio_transcript.done",
    "response.audio.delta",
    "session.input_audio.append",
    "session.output_audio.delta",
    "session.input_transcript.delta",
    "session.output_transcript.delta",
    "session.instructions.appended",
    "session.closed",
];

/// Audio-carrying event types: counted, never projected.
const MEDIA_EVENTS: [&str; 5] = [
    "input_audio_buffer.append",
    "response.output_audio.delta",
    "response.audio.delta",
    "session.input_audio.append",
    "session.output_audio.delta",
];

#[test]
fn every_documented_event_type_is_projected_or_counted() {
    let client = [
        json!({"type":"session.update","session":{"type":"realtime"}}),
        json!({"type":"transcription_session.update","session":{}}),
        json!({"type":"input_audio_buffer.append","audio":"QUJD"}),
        json!({"type":"input_audio_buffer.commit"}),
        json!({"type":"input_audio_buffer.clear"}),
        json!({"type":"output_audio_buffer.clear"}),
        json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[]}}),
        json!({"type":"conversation.item.retrieve","item_id":"i"}),
        json!({"type":"conversation.item.truncate","item_id":"i","content_index":0,"audio_end_ms":0}),
        json!({"type":"conversation.item.delete","item_id":"i"}),
        json!({"type":"response.create"}),
        json!({"type":"response.cancel"}),
        json!({"type":"session.instructions.append","instructions":"x"}),
        json!({"type":"session.thinking.append","text":"x"}),
        json!({"type":"session.commentary.append","text":"x"}),
        json!({"type":"session.input_audio.mute"}),
        json!({"type":"session.input_audio.unmute"}),
        json!({"type":"session.close"}),
        json!({"type":"response.item.create","item":{}}),
    ];
    let server = SERVER_EVENTS.map(|event| json!({"type":event,"event_id":"e","delta":"QUJD","audio":"QUJD"}));
    let messages = client
        .iter()
        .map(|m| (Sender::Client, m))
        .chain(server.iter().map(|m| (Sender::Upstream, m)));
    for (sender, message) in messages {
        let event = message["type"].as_str().unwrap();
        let payload = text(message);
        let mut mapped = Mapped::new();
        let mut session = open(&mut mapped, Events::Sideband);
        if sender == Sender::Client {
            session
                .admit(&mut mapped.writer, Opcode::Text, &payload)
                .unwrap_or_else(|r| panic!("{event}: {r:?}"));
        }
        session
            .project(&mut mapped.writer, sender, Opcode::Text, &payload)
            .unwrap();
        let records = records(&mapped);
        let media = MEDIA_EVENTS.contains(&event);
        assert_eq!(session.counts(sender).media_messages, u64::from(media), "{event}");
        assert_eq!(session.counts(sender).unreadable, 0, "{event}");
        let projected: Vec<_> = records.iter().filter(|r| r["source"]["event"] == event).collect();
        assert_eq!(projected.len(), usize::from(!media), "{event}: {records:?}");
    }
}

#[test]
fn media_counts_use_the_base64_length_without_decoding() {
    let rows = [
        (json!({"type":"input_audio_buffer.append","audio":"QQ=="}), 1),
        (json!({"type":"input_audio_buffer.append","audio":"QUI="}), 2),
        (json!({"type":"input_audio_buffer.append","audio":"QUJD"}), 3),
        (json!({"type":"input_audio_buffer.append","audio":"QUJDRA"}), 4),
        (json!({"type":"input_audio_buffer.append","audio":""}), 0),
        (json!({"type":"input_audio_buffer.append","audio":"QU/D"}), 3),
        (
            json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,QUJD"}]}}),
            3,
        ),
        (
            json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"DATA:image/png;base64,QQ=="}]}}),
            1,
        ),
        (
            json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"https://example.com/a.png"}]}}),
            0,
        ),
        (
            json!({"type":"response.create","response":{"input":[{"type":"message","role":"user","content":[{"type":"input_audio","audio":"QUJDRA=="}]}]}}),
            4,
        ),
    ];
    for (message, decoded) in rows {
        let mut payload = text(&message);
        // An escaped solidus is one base64 character.
        if let Some(at) = payload.windows(4).position(|w| w == b"QU/D") {
            payload.splice(at + 2..at + 3, *b"\\/");
        }
        let mut mapped = Mapped::new();
        let mut session = open(&mut mapped, Events::Realtime);
        session.admit(&mut mapped.writer, Opcode::Text, &payload).unwrap();
        session
            .project(&mut mapped.writer, Sender::Client, Opcode::Text, &payload)
            .unwrap();
        assert_eq!(session.counts(Sender::Client).decoded_bytes, decoded, "{message}");
    }
}

#[test]
fn a_session_publishes_its_counters_once_and_only_to_its_own_stream() {
    let mut mapped = Mapped::new();
    let mut session = open(&mut mapped, Events::Realtime);
    let commit = br#"{"type":"input_audio_buffer.commit"}"#;
    let mut other = mapped.store.create().unwrap();
    assert!(matches!(
        session.project(&mut other, Sender::Client, Opcode::Text, commit),
        Err(Error::Position)
    ));
    session.finish(&mut mapped.writer).unwrap();
    assert!(matches!(session.finish(&mut mapped.writer), Err(Error::Closed)));
    assert!(matches!(
        session.project(&mut mapped.writer, Sender::Client, Opcode::Text, commit),
        Err(Error::Closed)
    ));
    let records = records(&mapped);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["kind"], "realtime.counters");

    // Output audio is tallied for at most 16 open responses; the next one fails visibly.
    let mut mapped = Mapped::new();
    let mut session = open(&mut mapped, Events::Realtime);
    for n in 0..=16 {
        let created = text(&json!({"type":"response.created","response":{"id":format!("resp_{n}")}}));
        let projected = session.project(&mut mapped.writer, Sender::Upstream, Opcode::Text, &created);
        assert_eq!(projected.is_err_and(|e| matches!(e, Error::Limit)), n == 16, "{n}");
    }
}

/// A route over the mapped stream that records the response lifecycle it is told.
struct Lifecycle<'a> {
    writer: &'a mut Writer,
    calls: Vec<String>,
}

impl Route for Lifecycle<'_> {
    fn session(&mut self) -> &mut Writer {
        self.writer
    }
    fn requested(&mut self, request: &str) -> Result<(), ck_provider::codec::live::Refusal> {
        self.calls.push(format!("requested {request}"));
        Ok(())
    }
    fn rejected(&mut self, request: &str) {
        self.calls.push(format!("rejected {request}"));
    }
    fn started(&mut self, id: &str, request: Option<&str>) {
        self.calls.push(format!("started {id} {request:?}"));
    }
    fn done(&mut self, id: &str) {
        self.calls.push(format!("done {id}"));
    }
}

#[test]
fn the_response_lifecycle_comes_from_the_ids_events_carry() {
    // (sender, event, lifecycle reported)
    let cases: [(Sender, Value, Option<&str>); 8] = [
        // A Realtime start never names a client request, so none is recorded or refused.
        (Sender::Client, json!({"type":"response.create","event_id":"c1"}), None),
        (Sender::Client, json!({"type":"response.create"}), None),
        (
            Sender::Upstream,
            json!({"type":"error","error":{"type":"invalid_request_error","event_id":"c1"}}),
            None,
        ),
        (
            Sender::Upstream,
            json!({"type":"error","error":{"type":"server_error"}}),
            None,
        ),
        (
            Sender::Upstream,
            json!({"type":"response.created","event_id":"e1","response":{"id":"resp_1"}}),
            Some("started resp_1 None"),
        ),
        (
            Sender::Upstream,
            json!({"type":"response.done","event_id":"e2","response":{"id":"resp_1"}}),
            Some("done resp_1"),
        ),
        // An item event names a response only as `response_id`; it starts and ends nothing.
        (
            Sender::Upstream,
            json!({"type":"response.output_item.added","response_id":"resp_1"}),
            None,
        ),
        (Sender::Client, json!({"type":"response.cancel","event_id":"c2"}), None),
    ];
    let mut mapped = Mapped::new();
    let mut session = open(&mut mapped, Events::Realtime);
    for (sender, event, expected) in cases {
        let payload = text(&event);
        let mut route = Lifecycle {
            writer: &mut mapped.writer,
            calls: Vec::new(),
        };
        if sender == Sender::Client {
            session.admit(&mut route, Opcode::Text, &payload).unwrap();
        }
        session.project(&mut route, sender, Opcode::Text, &payload).unwrap();
        assert_eq!(route.calls, expected.into_iter().collect::<Vec<_>>(), "{event}");
    }
}

/// The largest counters record a session can publish fits `FINAL_RECORD_BYTES`, the room the
/// runtime holds for it: 64-byte identity ids, the most open responses, each with a 64-byte id
/// that escapes to twice its length, and room for every number to reach 20 digits.
#[test]
fn the_final_counters_fit_the_room_held_for_them() {
    let long = "i".repeat(64);
    let identity = Identity {
        request_id: LocalId::new(&long).unwrap(),
        stream_id: LocalId::new(&long).unwrap(),
        attempt: u64::MAX,
        direction: Direction::Response,
    };
    let start = Start {
        id: &long,
        model: &long,
        created: u64::MAX,
    };
    let admission = Admission {
        events: Events::Sideband,
        model: None,
    };
    let mut mapped = Mapped::new();
    let mut session = Session::new(&mut mapped.writer, identity, &start, admission).unwrap();
    let mut opened = 0;
    while opened < 64 {
        // Quotes escape to two bytes each in the record.
        let id = format!("{opened:02}{}", "\"".repeat(62));
        let created = text(&json!({"type":"response.created","response":{"id": id}}));
        if session
            .project(&mut mapped.writer, Sender::Upstream, Opcode::Text, &created)
            .is_err()
        {
            break;
        }
        opened += 1;
    }
    session.finish(&mut mapped.writer).unwrap();
    let output = String::from_utf8(mapped.output(&mapped.writer)).unwrap();
    let last = output.split_terminator("\n\n").last().unwrap();
    assert!(last.contains("realtime.counters"), "{last}");
    let responses = last.matches("response_id").count();
    assert_eq!(responses, opened, "every open response is listed");
    assert!(
        responses >= 16,
        "the most open responses a session tallies: {responses}"
    );
    // 14 counters and the byte count of each response may each grow to 20 digits.
    let digits = (14 + responses) * 20;
    let largest = last.len() + "\n\n".len() + digits;
    assert!(largest <= <Session as Projector>::FINAL_RECORD_BYTES, "{largest} bytes");
}
