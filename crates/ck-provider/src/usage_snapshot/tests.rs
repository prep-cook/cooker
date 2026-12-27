use super::*;

#[test]
fn empty_root_uses_latest_choice_counts_and_retains_root_metadata() {
    let mut usage = Usage::default();
    let root = CanonicalUsage {
        service_tier: Some("priority".into()),
        dimensions: vec![("audio_tokens", Dimension::Count(5))],
        final_snapshot: true,
        ..CanonicalUsage::default()
    };
    usage.replace(None, root.clone());
    let named = CanonicalUsage {
        total_tokens: Some(50),
        ..CanonicalUsage::default()
    };
    usage.replace(Some("tool:separate".into()), named.clone());
    for (index, output) in [(0, 1), (0, 2), (1, 1)] {
        usage.choice(
            index,
            CanonicalUsage {
                input_tokens: Some(3),
                output_tokens: Some(output),
                total_tokens: Some(77),
                ..CanonicalUsage::default()
            },
        );
    }
    usage.fill_missing_root_counts();
    assert_eq!(
        usage.attempt(),
        Some(&CanonicalUsage {
            input_tokens: Some(3),
            output_tokens: Some(3),
            total_tokens: Some(6),
            ..root
        })
    );
    assert_eq!(usage.scoped().collect::<Vec<_>>(), [("tool:separate", &named)]);
}

#[test]
fn root_keeps_explicit_zero_in_each_count_position() {
    for (total, input, output) in [(Some(0), None, None), (None, Some(0), None), (None, None, Some(0))] {
        let mut usage = Usage::default();
        let root = CanonicalUsage {
            total_tokens: total,
            input_tokens: input,
            output_tokens: output,
            ..CanonicalUsage::default()
        };
        usage.replace(None, root.clone());
        usage.choice(
            0,
            CanonicalUsage {
                total_tokens: Some(4),
                ..CanonicalUsage::default()
            },
        );
        usage.fill_missing_root_counts();
        assert_eq!(usage.attempt(), Some(&root));
    }
}

#[tokio::test]
async fn a_late_service_tier_can_cross_frames() {
    use crate::codec::event::{Direction, Emitter, Identity, LocalId, Scope};
    use ck_stream::{Config, FRAME_BYTES, Store, Terminal};
    let dir = std::env::temp_dir().join(format!("ck-usage-{}", uuid::Uuid::new_v4()));
    let mut cfg = Config::new(dir.clone());
    cfg.pool_bytes = Some(32 * FRAME_BYTES);
    cfg.max_event_bytes = 2 * FRAME_BYTES;
    cfg.max_metadata_bytes = 64 * 1024;
    cfg.header_slots = 4;
    cfg.workers = 1;
    let mut store = Store::with_clock(cfg, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let mut writer = store.create().unwrap();
    let mut emitter = Emitter::new(Identity {
        request_id: LocalId::new("r").unwrap(),
        stream_id: LocalId::new("s").unwrap(),
        attempt: 0,
        direction: Direction::Response,
    });
    // A tierless chunk fits in the stream, but decoding its nodes would exhaust metadata.
    let mut tierless = br#","choices":[],"pad":[0"#.to_vec();
    tierless.extend_from_slice(&b",0".repeat(4095));
    tierless.push(b']');
    for (kind, body) in [
        (Kind::ResponseStart, &br#", "model":"m""#[..]),
        (Kind::Chunk, &br#", "choices":[],"service_tier":"default""#[..]),
        (Kind::Chunk, tierless.as_slice()),
    ] {
        emitter
            .emit(&mut writer, kind, Scope::default(), |e| e.bytes(body), |_| Ok(()))
            .unwrap();
    }
    let prefix = b"id: 3\ndata: {\"x_ck\":{\"v\":1,\"request_id\":\"r\",\"stream_id\":\"s\",\"attempt\":0,\"seq\":3,\"direction\":\"response\"},\"pad\":\"";
    let pad = vec![b'x'; FRAME_BYTES - writer.committed().offset as usize - prefix.len() - 7];
    let last = emitter
        .emit(
            &mut writer,
            Kind::Chunk,
            Scope::default(),
            |e| {
                e.bytes(br#","pad":""#)?;
                e.bytes(&pad)?;
                e.bytes(br#"","service_tier":"priority","choices":[]"#)
            },
            |_| Ok(()),
        )
        .unwrap();
    let mut checking = store.reader(writer.id(), 0).unwrap();
    let mut spans = Vec::new();
    for _ in 0..4 {
        let Read::Record(lease) = checking.next().await.unwrap() else {
            panic!("missing record");
        };
        if lease.record().start == last.start {
            lease.visit(|span| spans.push(span.to_vec())).unwrap();
        }
    }
    assert!(spans[0].ends_with(br#""serv"#));
    assert!(spans[1].starts_with(br#"ice_tier""#));
    let reader = store.reader(writer.id(), 0).unwrap();
    writer.finish(Terminal::Done);
    let (_, facts) = read(writer.allocator(), reader).await;
    assert_eq!(facts.model.as_deref(), Some("m"));
    assert_eq!(facts.service_tier.as_deref(), Some("priority"));
    drop((writer, checking));
    store.shutdown().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
