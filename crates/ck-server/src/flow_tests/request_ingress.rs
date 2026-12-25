//! The client request: its replay from the request stream and its opt-ins.

use super::client_delivery::Fixture;
use super::*;

/// The upstream bytes of `owned` encoded for the Chat destination, and the document back.
fn encoded(owned: OwnedRequest, owner: &mut Writer) -> (Vec<u8>, OwnedRequest) {
    use ck_provider::codec::RequestEgress;
    let capability = codec::chat::request::ChatCapability;
    let fenced = match owned.fence(|view| codec::RequestFence::default().end(view, &capability)) {
        Ok(fenced) => fenced,
        Err(refusal) => panic!("fence refused: {:?}", refusal.0),
    };
    let egress = codec::chat::request::Egress {
        destination: fenced.validated().destination(),
        upstream_stream: true,
    };
    let output = egress.encode(&fenced.validated(), owner).unwrap();
    let mut bytes = Vec::new();
    while bytes.len() < output.len() {
        bytes.extend_from_slice(output.chunk(bytes.len()).unwrap());
    }
    drop(output);
    (bytes, fenced.into_request())
}

/// DataRef replay: one client body fed
/// to the Chat request ingress at different chunk boundaries gives the same canonical request
/// and the same upstream bytes, both from the in-memory document the ingress returns (the
/// first attempt) and from the request stream the request's input `DataRef` names (a later
/// attempt's `rebuild`).
#[test]
fn data_ref_replay_matches_the_in_memory_request() {
    let fixture = Fixture::new();
    let store = &fixture.store;
    let body = r#"{"model":"m","stream":true,"messages":[{"role":"system","content":"be brief"},{"role":"user","content":[{"type":"text","text":"héllo 🚀 \u00e9"}]}],"temperature":0.5,"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"a":{"type":"string"}}}}}]}"#.as_bytes();
    let mut seen: Option<(Vec<u8>, serde_json::Value)> = None;
    for chunk in [1, 3, 7, 64, body.len()] {
        let identity = Identity {
            request_id: local_id(),
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Request,
        };
        let mut upload = store.create().unwrap();
        let mut ingress = ck_translate::chat::request::Ingress::new(
            &mut upload,
            store,
            identity,
            Operation::Generate,
            body.len() as u64,
        )
        .unwrap();
        for part in body.chunks(chunk) {
            ingress.advance(&mut upload, part).unwrap();
        }
        ingress.finish(&mut upload, &ClientCapability).unwrap();
        let memory = ingress.into_request().unwrap();
        let upload = Upload(upload);
        let mut owner = upload.0.allocator();
        let (from_memory, _) = encoded(memory, &mut owner);
        let stored = rebuild(store, &upload, Operation::Generate).unwrap();
        let (from_store, _) = encoded(stored, &mut owner);
        assert_eq!(
            from_memory, from_store,
            "chunk {chunk}: memory and stored request differ"
        );
        let canonical: serde_json::Value = serde_json::from_slice(&from_store).unwrap();
        assert_eq!(canonical["messages"][1]["content"][0]["text"], "héllo 🚀 é");
        match &seen {
            None => seen = Some((from_store, canonical)),
            Some((bytes, value)) => {
                assert_eq!(&canonical, value, "chunk {chunk}: canonical request differs");
                assert_eq!(&from_store, bytes, "chunk {chunk}: upstream bytes differ");
            }
        }
        drop(owner);
    }
}

/// The client's own
/// `stream_options.include_usage` opt-in, read from its fenced request.
#[test]
fn include_usage_reads_the_client_opt_in() {
    let fixture = Fixture::new();
    let store = &fixture.store;
    for (body, opted_in) in [
        &br#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#[..],
        br#"{"model":"m","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}]}"#,
    ]
    .into_iter()
    .zip([false, true])
    {
        let identity = Identity {
            request_id: local_id(),
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Request,
        };
        let mut upload = store.create().unwrap();
        let mut ingress =
            ck_translate::chat::request::Ingress::new(&mut upload, store, identity, Operation::Generate, 1 << 16).unwrap();
        ingress.advance(&mut upload, body).unwrap();
        ingress.finish(&mut upload, &ClientCapability).unwrap();
        let owned = ingress.into_request().unwrap();
        assert_eq!(include_usage(owned.view().document).unwrap(), opted_in);
        upload.finish(Terminal::Gone);
    }
}
