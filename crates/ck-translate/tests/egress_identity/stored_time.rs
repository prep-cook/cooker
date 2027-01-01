//! A stored answer keeps its creation time, also one marked synthetic.

use super::*;
use codec::event::{Emitter, Kind, Scope};

/// What the `client` egress shows for a stored answer: its start names a creation time marked
/// synthetic, as a source without one leaves it.
fn replayed(client: Client, mode: BodyMode) -> Vec<u8> {
    let mut m = Mapped::new();
    let mut egress = client_egress(&mut m, client, mode, LocalId::new("resp_test").unwrap(), identity());
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    let mut emitter = Emitter::new(identity());
    for (kind, members, extension) in [
        (
            Kind::ResponseStart,
            r#","id":"a","model":"m","created":1234567890"#,
            r#","source":{"protocol":"anthropic"},"synthetic":["created"]"#,
        ),
        (
            Kind::Chunk,
            r#","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]"#,
            "",
        ),
        (Kind::Done, "", ""),
    ] {
        emitter
            .emit(
                &mut m.writer,
                kind,
                Scope::default(),
                |e| e.bytes(members.as_bytes()),
                |e| e.bytes(extension.as_bytes()),
            )
            .unwrap();
    }
    let mut output = Vec::new();
    while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
        egress.advance(&mut m.writer, lease, &mut output);
    }
    egress.finish();
    output
}

#[test]
fn a_stored_creation_time_is_repeated() {
    let events = data(&replayed(Client::Responses, BodyMode::Streaming));
    let responses: Vec<_> = events.iter().filter_map(|event| event.get("response")).collect();
    assert!(responses.len() > 1, "{events:?}");
    assert!(
        responses.iter().all(|response| response["created_at"] == 1_234_567_890),
        "{events:?}"
    );
    // A Chat stream shows each chunk's own time; only the body is built from the start.
    let body = replayed(Client::Chat, BodyMode::Buffered);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["created"], 1_234_567_890, "{body}");
}
