use super::{Document, Error, LocalId, Slot, Source, Value, json};

#[test]
fn packed_index_sizes() {
    assert_eq!(size_of::<Value>(), 32);
    assert_eq!(size_of::<Slot>(), 112);
    assert_eq!(size_of::<json::Slot>(), 56);
}

fn text(doc: &Document, node: usize) -> String {
    let mut chars = doc.chars(node).unwrap();
    let mut text = String::new();
    while let Some(c) = chars.next_scalar().unwrap() {
        text.push(c);
    }
    text
}

/// Ids live in the document's id table, charged with its other tables, and keep their text
/// when another document is absorbed.
#[test]
fn ids_are_charged_and_survive_absorb() {
    let directory = std::env::temp_dir().join(format!("ck-document-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(8 * ck_stream::FRAME_BYTES);
    config.max_event_bytes = ck_stream::FRAME_BYTES;
    config.header_slots = 4;
    config.workers = 1;
    let mut store =
        ck_stream::Store::with_clock(config, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let mut writer = store.create().unwrap();
    let mut doc = Document::streaming(&mut writer).unwrap();
    let a = doc.set_id(doc.root(), "a", LocalId::new("alpha").unwrap()).unwrap();
    let mut other = Document::streaming(&mut writer).unwrap();
    let b = other.set_id(other.root(), "b", LocalId::new("beta").unwrap()).unwrap();
    assert_eq!(text(&other, b), "beta");
    let root = doc.absorb(other).unwrap();
    let b = doc.member(root, "b").unwrap().unwrap();
    assert_eq!((text(&doc, a), text(&doc, b)), ("alpha".into(), "beta".into()));
    assert!(doc.ids.capacity() >= 2);
    assert_eq!(
        doc.metadata.bytes(),
        doc.nodes.capacity() * size_of::<Slot>()
            + doc.sources.capacity() * size_of::<Source>()
            + doc.ids.capacity() * size_of::<LocalId>()
    );
    drop((doc, writer));
    store.shutdown().unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn one_mb_conversation_metadata() {
    let mut body = String::from(r#"{"messages":["#);
    for i in 0..4096 {
        if i != 0 {
            body.push(',');
        }
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        body.push_str(&format!(r#"{{"role":"{role}","content":"{}"}}"#, "x".repeat(210)));
    }
    body.push_str("]}");
    body.push_str(&" ".repeat(1_000_000 - body.len()));
    let directory = std::env::temp_dir().join(format!("ck-index-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(512 * ck_stream::FRAME_BYTES);
    config.max_event_bytes = ck_stream::FRAME_BYTES;
    // Both indexes held together charged 8,807,752 bytes, 3,826,568 after import.
    // The quota also catches temporary overlap that neither snapshot would see.
    config.max_metadata_bytes = 4_000_000;
    config.header_slots = 4;
    config.workers = 1;
    let mut store =
        ck_stream::Store::with_clock(config, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let mut writer = store.create().unwrap();
    let before = store.used_metadata_bytes();
    let mut source = Source::new(&mut writer).unwrap();
    source.push_bytes(&mut writer, body.as_bytes()).unwrap();
    let mut scanner = json::Scanner::new(&mut writer, source.len()).unwrap();
    scanner.finish(&source).unwrap();
    let peak = store.used_metadata_bytes() - before;
    let doc = Document::from_scanned(&mut writer, source, scanner).unwrap();
    assert_eq!(doc.nodes.len(), 12_290);
    assert_eq!(doc.nodes.capacity(), doc.nodes.len());
    let retained = store.used_metadata_bytes() - before;
    drop((doc, writer));
    store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert!(peak <= 3_500_000, "{peak}");
    assert!(retained <= 1_400_000, "{retained}");
}

#[test]
fn refused_growth_keeps_capacity_charge_and_links() {
    crate::codec::chat::request::scale_tests::with_document(&serde_json::json!([1, 2]), |mut doc, _| {
        let capacity = doc.nodes.capacity();
        let bytes = doc.metadata.bytes();
        assert!(matches!(
            doc.reserve(1 << 20, 0, 0),
            Err(Error::Storage(ck_stream::Error::StorageExhausted))
        ));
        assert_eq!(doc.nodes.capacity(), capacity);
        assert_eq!(doc.metadata.bytes(), bytes);
        assert_eq!(doc.unsigned(doc.node(doc.root())?.first.unwrap())?, 1);
        for _ in 0..6 {
            doc.add(None, Value::Null)?;
        }
        assert_eq!(doc.nodes.capacity(), 12);
        assert_eq!(doc.metadata.bytes(), bytes + (12 - capacity) * size_of::<Slot>());
        Ok(())
    })
    .unwrap();
}

#[test]
fn absorb_remaps_array_positions_publication_and_origin_lists() {
    crate::codec::chat::request::scale_tests::with_document(
        &serde_json::json!({"items":[1,2,3]}),
        |mut other, owner| {
            let items = other.required(other.root(), "items")?;
            let first = other.node(items)?.first.unwrap();
            let second = other.node(first)?.next.unwrap();
            other.mark_published(first);
            other.mark_published_through(items, first);
            other.bind_origin(first, items, Some("a"))?;
            other.bind_origin(second, items, None)?;
            let mut doc = Document::streaming(owner)?;
            let base = doc.absorb(other)?;
            let items = doc.required(base, "items")?;
            let (first, second) = (first + base, second + base);
            assert_eq!(doc.unpublished_from(items)?, Some(second));
            assert_eq!(doc.origin(first)?, Some((items, Some("a"))));
            assert_eq!(doc.origins(items)?.collect::<Vec<_>>(), [first, second]);
            doc.unbind_origin(first)?;
            assert_eq!(doc.origins(items)?.collect::<Vec<_>>(), [second]);
            let last = doc.node(items)?.last.unwrap();
            assert_eq!(doc.unsigned(last)?, 3);
            assert_eq!(doc.element_index(items, last)?, 2);
            doc.detach(items, second)?;
            assert_eq!(doc.element_index(items, last)?, 1);
            assert_eq!(doc.node(second)?.revision, 1);
            Ok(())
        },
    )
    .unwrap();
}
