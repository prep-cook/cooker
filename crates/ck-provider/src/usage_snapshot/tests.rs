use super::*;
use crate::codec::event::{Direction, Emitter, Identity, LocalId, Scope};
use ck_stream::{Config, FRAME_BYTES, Store, Terminal};

#[test]
fn empty_root_uses_latest_choice_counts_and_retains_root_metadata() {
    let mut usage = Usage::default();
    let root = CanonicalUsage {
        service_tier: Some("priority".into()),
        cache_write_5m_tokens: Some(0),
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
                input_uncached_tokens: Some(1),
                cache_read_tokens: Some(1),
                cache_write_tokens: Some(1),
                cache_write_5m_tokens: Some(1),
                reasoning_tokens: Some(1),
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
            input_uncached_tokens: Some(1),
            cache_read_tokens: Some(1),
            cache_write_tokens: Some(1),
            reasoning_tokens: Some(2),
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

fn stream() -> (std::path::PathBuf, Store, Writer, Emitter) {
    stream_with_limit(2 * FRAME_BYTES)
}

fn stream_with_limit(limit: usize) -> (std::path::PathBuf, Store, Writer, Emitter) {
    let dir = std::env::temp_dir().join(format!("ck-usage-{}", uuid::Uuid::new_v4()));
    let mut cfg = Config::new(dir.clone());
    cfg.pool_bytes = Some(32 * FRAME_BYTES);
    cfg.max_event_bytes = limit;
    cfg.max_metadata_bytes = 64 * 1024;
    cfg.header_slots = 4;
    cfg.workers = 1;
    let store = Store::with_clock(cfg, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let writer = store.create().unwrap();
    let emitter = Emitter::new(Identity {
        request_id: LocalId::new("r").unwrap(),
        stream_id: LocalId::new("s").unwrap(),
        attempt: 0,
        direction: Direction::Response,
    });
    (dir, store, writer, emitter)
}

#[tokio::test]
async fn a_full_metadata_budget_preserves_usage() {
    let (dir, mut store, mut writer, mut emitter) = stream();
    emitter
        .emit(
            &mut writer,
            Kind::ResponseStart,
            Scope::default(),
            |e| e.bytes(br#","model":"m""#),
            |_| Ok(()),
        )
        .unwrap();
    // A second stream takes the next frame. Reading the usage now also needs a frame list.
    let mut other = store.create().unwrap();
    other.append(b"other").unwrap();
    let pad = vec![b'x'; FRAME_BYTES];
    emitter
        .emit(
            &mut writer,
            Kind::Usage,
            Scope::default(),
            |e| {
                e.bytes(br#","pad":""#)?;
                e.bytes(&pad)?;
                e.bytes(br#"","usage":{"total_tokens":7,"final":true}"#)
            },
            |_| Ok(()),
        )
        .unwrap();
    let reader = store.reader(writer.id(), 0).unwrap();
    writer.finish(Terminal::Done);
    let mut allocator = writer.allocator();
    let mut held = allocator.reserve_metadata(0).unwrap();
    for step in [1024, 32, 1] {
        while held.resize(held.bytes() + step).is_ok() {}
    }
    let (usage, facts) = read(allocator, reader).await;
    drop((held, writer, other));
    store.shutdown().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(facts.model.as_deref(), Some("m"));
    assert_eq!(usage.attempt().and_then(|u| u.total_tokens), Some(7));
}

#[tokio::test]
async fn a_late_service_tier_can_cross_frames() {
    let (dir, mut store, mut writer, mut emitter) = stream();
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

async fn large_usage(protocol: &str, value: String) -> Option<CanonicalUsage> {
    let (dir, mut store, mut writer, mut emitter) = stream_with_limit(32 * FRAME_BYTES);
    emitter
        .emit(
            &mut writer,
            Kind::ResponseStart,
            Scope::default(),
            |_| Ok(()),
            |_| Ok(()),
        )
        .unwrap();
    let body =
        format!(r#", "usage":{{"native":{{"protocol":"{protocol}","value":{value}}},"total_tokens":7,"final":true}}"#);
    emitter
        .emit(
            &mut writer,
            Kind::Usage,
            Scope::default(),
            |e| e.bytes(body.as_bytes()),
            |_| Ok(()),
        )
        .unwrap();
    let reader = store.reader(writer.id(), 0).unwrap();
    writer.finish(Terminal::Done);
    let (usage, _) = read(writer.allocator(), reader).await;
    drop(writer);
    store.shutdown().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    usage.attempt().cloned()
}

#[tokio::test]
async fn large_usage_skips_unread_nodes() {
    let value = format!(
        r#"{{"codex_rollout_budget_units":1.2300,"extra":[0{}]}}"#,
        ",0".repeat(200_000)
    );
    assert_eq!(
        large_usage("responses", value).await,
        Some(CanonicalUsage {
            total_tokens: Some(7),
            dimensions: vec![("codex_rollout_budget_units", Dimension::Decimal("1.2300".into()))],
            final_snapshot: true,
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn large_usage_reads_tier_and_nested_counts_after_unknown_members() {
    let value = format!(
        r#"{{"more":[["雪\"}}]",0{0}]],"server_tool_use":{{"other":[0{0}],"web_\u0073earch_requests":3}},"service_tier":"priority"}}"#,
        ",0".repeat(100_000)
    );
    assert_eq!(
        large_usage("anthropic", value).await,
        Some(CanonicalUsage {
            total_tokens: Some(7),
            service_tier: Some("priority".into()),
            dimensions: vec![("web_search_requests", Dimension::Count(3))],
            final_snapshot: true,
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn projected_usage_matches_full_decode_for_choices_and_named_scopes() {
    let (dir, mut store, mut writer, mut emitter) = stream();
    let mut full = store.reader(writer.id(), 0).unwrap();
    let reader = store.reader(writer.id(), 0).unwrap();
    emitter
        .emit(
            &mut writer,
            Kind::ResponseStart,
            Scope::default(),
            |_| Ok(()),
            |_| Ok(()),
        )
        .unwrap();
    internal::next(&mut writer, &mut full).unwrap();
    let mut expected = Usage::default();
    for (choice_index, scope) in [(Some(0), ""), (Some(1), ""), (None, r#", "scope":"tool""#)] {
        emitter
            .emit(
                &mut writer,
                Kind::Usage,
                Scope {
                    choice_index,
                    ..Default::default()
                },
                |e| {
                    e.bytes(scope.as_bytes())?;
                    e.bytes(
                        br#", "usage":{"input_tokens":20,"output_tokens":5,"total_tokens":25,"reasoning_tokens":2"#,
                    )?;
                    e.bytes(br#", "input_uncached_tokens":7,"cache_read_tokens":3,"cache_write_tokens":10"#)?;
                    e.bytes(br#", "cache_write_by_ttl":{"300":1,"3600":2,"1800":3,"43200":4},"final":true"#)?;
                    e.bytes(br#", "native":{"value":{"prompt_tokens_details":{"audio_tokens":1,"text_tokens":[1,2]}"#)?;
                    e.bytes(br#", "completion_tokens_details":{"accepted_prediction_tokens":2}},"protocol":"chat"}}"#)
                },
                |_| Ok(()),
            )
            .unwrap();
        let (_, doc) = internal::next(&mut writer, &mut full).unwrap();
        observe(&doc, &mut expected).unwrap();
    }
    writer.finish(Terminal::Done);
    let (usage, _) = read(writer.allocator(), reader).await;
    assert_eq!(usage, expected);
    drop((writer, full));
    store.shutdown().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn large_unread_members_before_the_usage_do_not_lose_it() {
    let (dir, mut store, mut writer, mut emitter) = stream_with_limit(32 * FRAME_BYTES);
    let unread = format!("[0{}]", ",0".repeat(100_000));
    for (kind, body) in [
        (Kind::ResponseStart, format!(r#", "extra":{unread},"model":"m""#)),
        (
            Kind::Chunk,
            format!(r#", "choices":[{{"logprobs":{{"content":{unread}}}}}],"service_tier":"priority""#),
        ),
        (Kind::Usage, r#", "usage":{"total_tokens":7,"final":true}"#.to_owned()),
    ] {
        emitter
            .emit(
                &mut writer,
                kind,
                Scope::default(),
                |e| e.bytes(body.as_bytes()),
                |_| Ok(()),
            )
            .unwrap();
    }
    let reader = store.reader(writer.id(), 0).unwrap();
    writer.finish(Terminal::Done);
    let (usage, facts) = read(writer.allocator(), reader).await;
    drop(writer);
    store.shutdown().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(facts.model.as_deref(), Some("m"));
    assert_eq!(facts.service_tier.as_deref(), Some("priority"));
    assert_eq!(usage.attempt().and_then(|usage| usage.total_tokens), Some(7));
}
