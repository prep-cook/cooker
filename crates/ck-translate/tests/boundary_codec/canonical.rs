use super::{BUDGET, Error, Mapped, Result, encode, json, scratch_bytes};

struct TextDestination;

impl ck_provider::codec::Capability for TextDestination {
    fn destination(&self) -> &'static str {
        "text-destination"
    }

    fn validate(&self, request: ck_provider::codec::RequestView<'_>) -> Result<()> {
        if request.operation != ck_provider::codec::Operation::Generate {
            return Err(Error::Unsupported);
        }
        let doc = request.document;
        if let Some(modalities) = doc.member(doc.root(), "modalities")? {
            for index in doc.children(modalities)? {
                if !doc.string_is(index, "text")? {
                    return Err(Error::Unsupported);
                }
            }
        }
        Ok(())
    }
}

#[test]
fn request_end_rejects_late_semantics_before_authorizing_egress() {
    use ck_provider::codec::{Operation, RequestIngress, event::Direction};
    use ck_translate::chat::request::Ingress;
    let mut mapped = Mapped::new();
    let mut ingress = Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Generate,
        BUDGET as u64,
    )
    .unwrap();
    ingress
        .advance(
            &mut mapped.writer,
            br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"modalities":["#,
        )
        .unwrap();
    let prefix = mapped.output(&mapped.writer);
    let prefix = std::str::from_utf8(&prefix).unwrap();
    assert!(prefix.contains("event: x_ck.request.field\n"));
    assert!(!prefix.contains("event: x_ck.request.end\n"));
    ingress.advance(&mut mapped.writer, br#""audio"]}"#).unwrap();
    assert!(matches!(
        ingress.finish(&mut mapped.writer, &TextDestination),
        Err(Error::Unsupported)
    ));
    let bytes = mapped.output(&mapped.writer);
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains("event: x_ck.request.end\n"));
    assert!(!text.contains("event: x_ck.done\n"));
    assert!(text.contains("event: x_ck.error\n"));
}

fn document(mapped: &mut Mapped, bytes: &[u8]) -> ck_provider::codec::document::Document {
    let mut source = ck_provider::codec::source::Source::new(&mut mapped.writer).unwrap();
    source.push_bytes(&mut mapped.writer, bytes).unwrap();
    ck_provider::codec::document::Document::parse(&mut mapped.writer, source, BUDGET as u64).unwrap()
}

#[test]
fn validated_request_binds_destination_operation_and_source() {
    use ck_provider::codec::{Operation, RequestFence, RequestView};
    let mut mapped = Mapped::new();
    let doc = document(
        &mut mapped,
        br#"{"model":"m","messages":[],"unknown":{"vendor":true},"modalities":["text"]}"#,
    );
    let media = ck_provider::codec::media::Registry::new(&mut mapped.writer).unwrap();
    let request = RequestView {
        document: &doc,
        media: &media,
        operation: Operation::Generate,
    };
    let validated = RequestFence::default().end(request, &TextDestination).unwrap();
    assert_eq!(
        validated.for_destination("text-destination").unwrap().operation,
        Operation::Generate
    );
    assert!(matches!(
        validated.for_destination("another-destination"),
        Err(Error::Destination)
    ));
    for operation in [Operation::CountTokens, Operation::Compact] {
        assert!(matches!(
            RequestFence::default().end(RequestView { operation, ..request }, &TextDestination),
            Err(Error::Unsupported)
        ));
    }
    let mut foreign = Mapped::new();
    assert!(matches!(doc.check_owner(&foreign.writer), Err(Error::Position)));
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    foreign.push(b"{}").unwrap();
    assert!(matches!(scanner.finish(&foreign.source), Err(Error::Position)));
}

struct AnyDocument;

impl ck_provider::codec::Capability for AnyDocument {
    fn destination(&self) -> &'static str {
        "any-document"
    }

    fn validate(&self, _: ck_provider::codec::RequestView<'_>) -> Result<()> {
        Ok(())
    }
}

#[test]
fn fence_refuses_operations_a_destination_does_not_admit() {
    use ck_provider::codec::{ClientCapability, Media, Operation, RequestFence, RequestView};
    let mut mapped = Mapped::new();
    let doc = document(&mut mapped, br#"{"model":"m"}"#);
    let media = ck_provider::codec::media::Registry::new(&mut mapped.writer).unwrap();
    // (operation, request.start name, admitted by a destination that declares no operations)
    let cases = [
        (Operation::Generate, "generate", true),
        (Operation::CountTokens, "count_tokens", true),
        (Operation::Compact, "compact", true),
        (Operation::Media(Media::ImageGenerate), "image_generate", false),
        (Operation::Media(Media::ImageEdit), "image_edit", false),
        (Operation::Media(Media::Speech), "speech", false),
        (Operation::Media(Media::VideoCreate), "video_create", false),
        (Operation::Media(Media::VideoEdit), "video_edit", false),
        (Operation::Media(Media::VideoExtend), "video_extend", false),
        (Operation::Media(Media::VideoRetrieve), "video_retrieve", false),
        (Operation::Media(Media::VideoContent), "video_content", false),
        (Operation::AlphaSearch, "alpha_search", false),
    ];
    for (operation, name, admitted) in cases {
        assert_eq!(operation.name(), name);
        let request = RequestView {
            document: &doc,
            media: &media,
            operation,
        };
        let fenced = RequestFence::default().end(request, &AnyDocument);
        assert_eq!(fenced.is_ok(), admitted, "{name}");
        if !admitted {
            assert!(matches!(fenced, Err(Error::Unsupported)), "{name}");
        }
        assert!(
            RequestFence::default().end(request, &ClientCapability).is_ok(),
            "{name}"
        );
    }
}

pub(super) fn identity(direction: ck_provider::codec::event::Direction) -> ck_provider::codec::event::Identity {
    use ck_provider::codec::event::{Identity, LocalId};
    Identity {
        request_id: LocalId::new("request-1").unwrap(),
        stream_id: LocalId::new("stream-1").unwrap(),
        attempt: 3,
        direction,
    }
}

#[test]
fn canonical_events_bind_sequence_and_keep_wire_control_fields_opaque() {
    use ck_provider::codec::event::{Direction, Emitter, Kind, Scope};
    let mut mapped = Mapped::new();
    let source = super::codec_source(
        &mut mapped.writer,
        br#"{"x_ck":{"v":99,"attempt":999,"media":[{"media_id":"spoof"}]},"unknown":[null,0]}"#,
    );
    let document = ck_provider::codec::document::Document::parse(&mut mapped.writer, source, BUDGET as u64).unwrap();
    let output = &mut mapped.writer;
    let mut emitter = Emitter::new(identity(Direction::Response));
    emitter
        .emit(
            output,
            Kind::ResponseStart,
            Scope::default(),
            |e| e.bytes(br#", "id":"native","model":"m","created":0"#),
            |_| Ok(()),
        )
        .unwrap();
    emitter
        .emit(
            output,
            Kind::Opaque,
            Scope {
                choice_index: Some(0),
                ..Scope::default()
            },
            |e| {
                e.bytes(b",\"name\":\"vendor\",\"format\":\"json\",\"value\":")?;
                document.write(document.root(), e)
            },
            |e| e.bytes(b",\"source\":{\"protocol\":\"chat\",\"event\":\"vendor\"}"),
        )
        .unwrap();
    emitter
        .emit(output, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))
        .unwrap();
    let before = output.committed();
    assert!(matches!(
        emitter.emit(output, Kind::Heartbeat, Scope::default(), |_| Ok(()), |_| Ok(())),
        Err(Error::Closed)
    ));
    assert_eq!(output.committed(), before);
    let bytes = mapped.output(&mapped.writer);
    let text = std::str::from_utf8(&bytes).unwrap();
    let records: Vec<_> = text.trim_end().split("\n\n").collect();
    assert_eq!(records.len(), 3);
    for (sequence, record) in records.iter().enumerate() {
        let id = record.lines().find_map(|line| line.strip_prefix("id: ")).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(record.lines().find_map(|line| line.strip_prefix("data: ")).unwrap()).unwrap();
        assert_eq!(id.parse::<usize>().unwrap(), sequence);
        assert_eq!(value["x_ck"]["seq"], sequence);
        assert_eq!(value["x_ck"]["attempt"], 3);
        assert_eq!(value["x_ck"]["v"], 1);
        assert_eq!(value["x_ck"]["request_id"], "request-1");
        if sequence == 1 {
            assert_eq!(value["value"]["x_ck"]["attempt"], 999);
            assert_eq!(value["value"]["unknown"], serde_json::json!([null, 0]));
            assert_eq!(value["x_ck"]["choice_index"], 0);
        }
    }
}

#[test]
fn canonical_request_end_requires_its_own_validated_document() {
    use ck_provider::codec::{
        Operation, RequestFence, RequestView,
        event::{Direction, Emitter, Kind, Scope},
    };
    let mut mapped = Mapped::new();
    let doc = document(&mut mapped, b"{\"modalities\":[\"text\"]}");
    let media = ck_provider::codec::media::Registry::new(&mut mapped.writer).unwrap();
    let view = RequestView {
        document: &doc,
        media: &media,
        operation: Operation::Generate,
    };
    let output = &mut mapped.writer;
    let mut emitter = Emitter::new(identity(Direction::Request));
    emitter.request_start(output, view).unwrap();
    assert!(matches!(
        emitter.emit(output, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(())),
        Err(Error::Schema)
    ));
    assert!(matches!(
        emitter.emit(output, Kind::RequestEnd, Scope::default(), |_| Ok(()), |_| Ok(())),
        Err(Error::Schema)
    ));
    let mut foreign = Mapped::new();
    let foreign_doc = document(&mut foreign, b"{}");
    let foreign_media = ck_provider::codec::media::Registry::new(&mut foreign.writer).unwrap();
    let foreign_ready = RequestFence::default()
        .end(
            RequestView {
                document: &foreign_doc,
                media: &foreign_media,
                operation: Operation::Generate,
            },
            &TextDestination,
        )
        .unwrap();
    assert!(matches!(
        emitter.request_end(output, &foreign_ready),
        Err(Error::Position)
    ));
    let ready = RequestFence::default().end(view, &TextDestination).unwrap();
    emitter.request_end(output, &ready).unwrap();
    emitter
        .emit(output, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))
        .unwrap();
    let bytes = mapped.output(&mapped.writer);
    let text = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(text.matches("event: x_ck.request.end\n").count(), 1);
    assert!(text.ends_with("\n\n"));
}

#[test]
fn canonical_media_data_obeys_chunk_ceiling_and_failed_output_is_not_published() {
    use ck_provider::codec::event::{Direction, Emitter, Kind, LocalId, Scope};
    let mut mapped = Mapped::new();
    let output = &mut mapped.writer;
    let mut emitter = Emitter::new(identity(Direction::Response));
    emitter
        .emit(
            output,
            Kind::ResponseStart,
            Scope::default(),
            |e| e.bytes(b",\"id\":\"native\",\"model\":\"m\",\"created\":0"),
            |_| Ok(()),
        )
        .unwrap();
    let scope = Scope {
        media_id: Some(LocalId::new("media-1").unwrap()),
        ..Scope::default()
    };
    emitter
        .emit(
            output,
            Kind::MediaStart,
            scope,
            |e| e.bytes(b",\"kind\":\"audio\",\"mime\":\"audio/pcm\",\"encoding\":\"base64\""),
            |_| Ok(()),
        )
        .unwrap();
    let before = output.committed();
    let too_large = "A".repeat(50_000);
    assert!(matches!(
        emitter.emit(
            output,
            Kind::Data,
            scope,
            |e| {
                e.bytes(b",\"index\":0,\"offset\":0,\"bytes\":")?;
                e.string(&too_large)
            },
            |_| Ok(())
        ),
        Err(Error::EventTooLarge)
    ));
    assert_eq!(output.committed(), before);
    let data = "A".repeat(49_152);
    let record = emitter
        .emit(
            output,
            Kind::Data,
            scope,
            |e| {
                e.bytes(b",\"index\":0,\"offset\":0,\"bytes\":")?;
                e.string(&data)
            },
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(record.start, before);
    assert!(record.len() <= 50_000);
    let bytes = mapped.output(&mapped.writer);
    let text = std::str::from_utf8(&bytes).unwrap();
    let value: serde_json::Value = serde_json::from_str(
        text.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .next_back()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(value["x_ck"]["seq"], 2);
    use base64::Engine;
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(value["bytes"].as_str().unwrap())
            .unwrap(),
        vec![0; ck_provider::codec::DATA_CHUNK_BYTES]
    );
}

#[test]
fn scratch_input_and_external_output_do_not_publish_or_release_canonical_bytes() {
    use ck_provider::codec::event::{Direction, Emitter, Kind, Scope};
    let mut mapped = Mapped::new();
    mapped.push(b"{\"text\":\"kept\"}").unwrap();
    assert!(mapped.output(&mapped.writer).is_empty());
    let mut emitter = Emitter::new(identity(Direction::Response));
    emitter
        .emit(
            &mut mapped.writer,
            Kind::ResponseStart,
            Scope::default(),
            |e| e.bytes(b",\"id\":\"r\",\"model\":\"m\",\"created\":0"),
            |_| Ok(()),
        )
        .unwrap();
    let before = mapped.output(&mapped.writer);
    let external = encode::scratch(&mut mapped.writer, |e| e.bytes(b"external")).unwrap();
    mapped.source.release_before(mapped.source.len()).unwrap();
    assert_eq!(mapped.output(&mapped.writer), before);
    assert_eq!(scratch_bytes(&external), b"external");
}
