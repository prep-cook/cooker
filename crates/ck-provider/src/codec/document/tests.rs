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
    // The scan peaked at 3,317,744 bytes. The peak now comes during import (2,369,688),
    // when the scanned slots and the document overlap. The quota bounds both phases.
    super::with_one_mb_conversation(2_370_000, |body, store, writer| {
        let mut source = Source::new(writer).unwrap();
        source.push_bytes(writer, body).unwrap();
        let mut scanner = json::Scanner::new(writer, source.len()).unwrap();
        scanner.finish(&source).unwrap();
        assert!(store.used_metadata_bytes() <= 1_000_000);
        let doc = Document::from_scanned(writer, source, scanner).unwrap();
        assert_eq!(doc.nodes.len(), 12_291);
        assert_eq!(doc.nodes.capacity(), doc.nodes.len());
        assert!(store.used_metadata_bytes() <= 1_400_000);
    });
}

#[test]
fn one_mb_conversation_pending_metadata() {
    // Peak with both indexes live: 5,401,824 bytes with all names, 3,078,296 with open names.
    super::with_one_mb_conversation(3_080_000, |body, store, writer| {
        let mut pending = super::pending::Pending::new(writer, body.len() as u64).unwrap();
        let mut peak = 0;
        for chunk in body.chunks(64 * 1024) {
            pending.advance(writer, chunk).unwrap();
            peak = peak.max(store.used_metadata_bytes());
        }
        pending.finish().unwrap();
        peak = peak.max(store.used_metadata_bytes());
        assert!(peak <= 3_078_296, "{peak}");
    });
}

#[test]
fn parsed_event_charges_spare_nodes_before_editing() {
    crate::codec::chat::request::scale_tests::with_document(&serde_json::json!({}), |_, owner| {
        let mut source = Source::new(owner)?;
        source.push_bytes(owner, br#"{"reasoning":"text"}"#)?;
        let mut doc = Document::parse_with_spare(owner, source, 100, 2)?;
        let bytes = doc.metadata.bytes();
        assert_eq!(bytes, Document::table_bytes(4, doc.sources.capacity(), 0).unwrap());
        doc.add(None, Value::Fragments)?;
        doc.add(None, Value::Null)?;
        assert_eq!(doc.nodes.capacity(), 4);
        assert_eq!(doc.metadata.bytes(), bytes);
        Ok(())
    })
    .unwrap();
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
            super::CHILD_STEPS.set(0);
            assert_eq!(doc.element_index(items, last)?, 2);
            assert_eq!(super::CHILD_STEPS.get(), 0);
            doc.detach(items, second)?;
            assert_eq!(doc.element_index(items, last)?, 1);
            assert_eq!(doc.node(second)?.revision, 1);
            Ok(())
        },
    )
    .unwrap();
}
