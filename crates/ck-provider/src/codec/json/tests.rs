use super::*;
use crate::codec::chat::request::scale_tests::with_document;

/// The floor is the first key of a still open object that no document has taken over.
#[test]
fn the_raw_floor_follows_the_unbound_keys_of_open_objects() {
    let body: &[u8] = br#"{"a":{"b":1},"c":{"d":{"e":2},"#;
    let key = |name: u8| {
        let start = body.iter().position(|&byte| byte == name).unwrap() as u64 - 1;
        Span { start, end: start + 3 }
    };
    with_document(&serde_json::json!({}), |_, owner| {
        let mut source = Source::new(owner)?;
        source.push_bytes(owner, body)?;
        let mut scanner = Scanner::new(owner, body.len() as u64)?;
        scanner.advance(&source)?;
        assert_eq!(scanner.keys.len(), 3);
        assert_eq!(scanner.raw_floor(), key(b'a').start);
        scanner.bind_key(key(b'a'), Name::Static("a"));
        assert_eq!(scanner.raw_floor(), key(b'c').start);
        scanner.bind_key(key(b'c'), Name::Static("c"));
        assert_eq!(scanner.raw_floor(), key(b'd').start);
        // The keys left unbound, `b` and `e`, are of closed objects.
        scanner.bind_key(key(b'd'), Name::Static("d"));
        assert_eq!(scanner.raw_floor(), body.len() as u64);
        Ok(())
    })
    .unwrap();
}

#[test]
fn closing_a_wide_object_removes_only_its_own_keys() {
    with_document(&serde_json::json!({}), |_, owner| {
        let mut body = String::from(r#"{"outer":{ "#);
        for i in 0..4096 {
            body.push_str(&format!(r#""{i}":0,"#));
        }
        body.push_str(r#""outer":1"#);
        let mut source = Source::new(owner)?;
        source.push_bytes(owner, body.as_bytes())?;
        let mut scanner = Scanner::new(owner, 100_000)?;
        scanner.advance(&source)?;
        assert_eq!(scanner.keys.len(), 4098);
        assert_eq!(
            scanner.metadata.bytes(),
            scanner.nodes.capacity() * size_of::<Slot>()
                + scanner.frames.capacity() * size_of::<Frame>()
                + scanner.keys.capacity() * size_of::<Key>()
                + scanner.key_heads.bytes()
        );
        let inner = scanner.keys.last().unwrap();
        let head = (inner.parent, inner.hash);
        assert!(scanner.key_heads.contains_key(&head));
        source.push_bytes(owner, b"},")?;
        scanner.advance(&source)?;
        assert_eq!(scanner.keys.len(), 1);
        assert!(!scanner.key_heads.contains_key(&head));
        source.push_bytes(owner, br#""out\u0065r":2}"#)?;
        assert!(matches!(scanner.finish(&source), Err(Error::DuplicateKey)));
        Ok(())
    })
    .unwrap();
}

#[test]
fn links_and_lengths_do_not_wrap() {
    let last = u32::MAX as usize - 1;
    let mut link = Link::new(last).unwrap();
    assert_eq!(link.get(), Some(last));
    assert!(matches!(Link::new(last + 1), Err(Error::Limit)));
    assert!(matches!(link.shift(1), Err(Error::Limit)));
    let start = 1 << 40;
    let end = start + u64::from(u32::MAX);
    let span = Span { start, end };
    assert_eq!(Range::new(span).unwrap().span(), span);
    assert!(matches!(Range::new(Span { start, end: end + 1 }), Err(Error::Limit)));
}

#[test]
fn scanner_growth_charges_only_the_capacity_it_keeps() {
    with_document(&serde_json::json!({}), |_, owner| {
        let mut scanner = Scanner::new(owner, 100)?;
        for _ in 0..8 {
            scanner.value(Kind::Null, Span::default())?;
        }
        assert_eq!(scanner.metadata.bytes(), 8 * size_of::<Slot>());
        assert!(matches!(
            scanner.reserve(2 << 20, 0, 0),
            Err(Error::Storage(ck_stream::Error::StorageExhausted))
        ));
        assert_eq!(scanner.nodes.capacity(), 8);
        assert_eq!(scanner.metadata.bytes(), 8 * size_of::<Slot>());
        scanner.value(Kind::Bool, Span::default())?;
        assert_eq!(scanner.nodes[0].kind, Kind::Null);
        assert_eq!(scanner.nodes.capacity(), 12);
        assert_eq!(scanner.metadata.bytes(), 12 * size_of::<Slot>());
        Ok(())
    })
    .unwrap();
}
