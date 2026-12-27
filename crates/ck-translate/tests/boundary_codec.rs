#[path = "boundary_codec/canonical.rs"]
mod canonical;

#[path = "semantic/records.rs"]
mod semantic;

use ck_provider::codec::{Error, Result, document::Document, encode, json, source::Source, sse};
use semantic::Mapped;

const BUDGET: usize = 1024 * 1024;

fn scratch_bytes(lease: &ck_stream::ScratchLease) -> Vec<u8> {
    let mut result = Vec::new();
    while result.len() < lease.len() {
        result.extend_from_slice(lease.chunk(result.len()).unwrap());
    }
    result
}

fn round_trip(mapped: &mut Mapped, scanner: json::Scanner, input: &[u8]) -> Document {
    let empty = Source::new(&mut mapped.writer).unwrap();
    let source = std::mem::replace(&mut mapped.source, empty);
    let doc = Document::from_scanned(&mut mapped.writer, source, scanner).unwrap();
    let bytes = encode::owned(|e| doc.write(doc.root(), e), |_| true).unwrap().unwrap();
    let parse = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).unwrap();
    assert_eq!(parse(&bytes), parse(input));
    doc
}

#[test]
fn fragmented_source_packs_frames_without_losing_parser_positions() {
    let mut bytes = br#"{"payload":""#.to_vec();
    bytes.extend(std::iter::repeat_n(b'a', 80_003));
    bytes.extend_from_slice(br#"","tail":"\ud83d\ude80"}"#);
    let frames = bytes.len().div_ceil(ck_stream::FRAME_BYTES);
    for width in [1, 7] {
        let mut mapped = Mapped::new();
        let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
        for fragment in bytes.chunks(width) {
            mapped.push(fragment).unwrap();
            scanner.advance(&mapped.source).unwrap();
        }
        scanner.finish(&mapped.source).unwrap();
        assert_eq!(mapped.store.used_frames() as usize, frames);
        assert!(mapped.source.equals(scanner.nodes()[0].span, &bytes).unwrap());
        let mut doc = round_trip(&mut mapped, scanner, &bytes);
        doc.release_input_before(ck_stream::FRAME_BYTES as u64).unwrap();
        assert_eq!(mapped.store.used_frames() as usize, frames - 1);
        assert!(matches!(
            doc.input()
                .cursor(ck_provider::codec::source::Span { start: 0, end: 1 }),
            Err(Error::Position)
        ));
        assert!(
            doc.input()
                .equals(
                    ck_provider::codec::source::Span {
                        start: ck_stream::FRAME_BYTES as u64,
                        end: bytes.len() as u64,
                    },
                    &bytes[ck_stream::FRAME_BYTES..]
                )
                .unwrap()
        );
    }
}

#[test]
fn json_unknown_values_round_trip_across_every_fragment_boundary() {
    let bytes = br#" { "known": "text", "unknown": [null, false, 0, -0.5e+2, {"\u0061":"\ud83d\ude00","empty":""}], "x_ck":{"attempt":999,"media":[{"media_id":"forged"}]} } "#;
    for split in 0..=bytes.len() {
        let mut mapped = Mapped::new();
        let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
        mapped.push(&bytes[..split]).unwrap();
        scanner.advance(&mapped.source).unwrap();
        mapped.push(&bytes[split..]).unwrap();
        scanner.finish(&mapped.source).unwrap();
        round_trip(&mut mapped, scanner, bytes);
    }
}

#[test]
fn json_duplicate_keys_compare_decoded_unicode_at_every_depth() {
    for bytes in [
        br#"{"a":1,"\u0061":2}"#.as_slice(),
        br#"{"nested":[{"\ud83d\ude00":null,"\uD83D\uDE00":false}]}"#,
        "{\"é\":1,\"\\u00e9\":2}".as_bytes(),
    ] {
        let mut mapped = Mapped::new();
        let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
        let mut error = None;
        for byte in bytes {
            mapped.push(&[*byte]).unwrap();
            if let Err(found) = scanner.advance(&mapped.source) {
                error = Some(found);
                break;
            }
        }
        assert!(matches!(error, Some(Error::DuplicateKey)));
        assert!(matches!(scanner.finish(&mapped.source), Err(Error::Closed)));
    }
    let mut mapped = Mapped::new();
    mapped.push(br#"{"a":1,"nested":{"a":2},"other":{"a":3}}"#).unwrap();
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    scanner.finish(&mapped.source).unwrap();
    let nested = scanner.member(&mapped.source, 0, "nested").unwrap().unwrap();
    let value = scanner.member(&mapped.source, nested, "a").unwrap().unwrap();
    assert!(mapped.source.equals(scanner.nodes()[value].span, b"2").unwrap());
}

#[test]
fn json_rejects_malformed_utf8_syntax_and_truncated_values() {
    let cases: &[&[u8]] = &[
        b"",
        b"{",
        b"[1,]",
        b"{\"a\":1,}",
        b"{\"a\" 1}",
        b"[true false]",
        b"01",
        b"-",
        b"1.",
        b"1e+",
        b"NaN",
        b"Infinity",
        b"true false",
        b"\"unterminated",
        b"\"\\uD800\"",
        b"\"\\uDC00\"",
        b"\"\\x41\"",
        b"\"raw\nline\"",
        b"\"\xc0\xaf\"",
        b"\"\xed\xa0\x80\"",
        b"\"\xf4\x90\x80\x80\"",
        b"\"\xe2\x82",
    ];
    for bytes in cases {
        for split in 0..=bytes.len() {
            let mut mapped = Mapped::new();
            let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
            mapped.push(&bytes[..split]).unwrap();
            let result = scanner.advance(&mapped.source).and_then(|()| {
                mapped.push(&bytes[split..])?;
                scanner.finish(&mapped.source)
            });
            assert!(result.is_err(), "accepted {bytes:?} at split {split}");
        }
    }
}

#[test]
fn json_cross_frame_string_and_source_positions_remain_exact() {
    let mut bytes = b"{\"payload\":\"".to_vec();
    bytes.extend(std::iter::repeat_n(b'a', ck_stream::FRAME_BYTES));
    bytes.extend_from_slice("🚀\",\"unknown\":{\"null\":null}}".as_bytes());
    let mut mapped = Mapped::new();
    mapped.push(&bytes).unwrap();
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    scanner.finish(&mapped.source).unwrap();
    let payload = scanner.member(&mapped.source, 0, "payload").unwrap().unwrap();
    let span = scanner.nodes()[payload].span;
    let mut chunks = 0;
    mapped
        .source
        .visit(span, |_| {
            chunks += 1;
            Ok(())
        })
        .unwrap();
    assert!(chunks > 1);
    assert!(mapped.source.equals(scanner.nodes()[0].span, &bytes).unwrap());
    round_trip(&mut mapped, scanner, &bytes);
}

#[test]
fn sse_multiline_data_and_unknown_provenance_survive_all_delimiters() {
    for newline in ["\n", "\r\n", "\r"] {
        let text = [
            ": comment",
            "id: upstream-7",
            "retry: 123",
            "vendor: keep",
            "event: surprise",
            "data: {\"text\":\"你好\",",
            "data: \"unknown\":[null,0]}",
            "",
            "",
        ]
        .join(newline);
        for split in 0..=text.len() {
            let mut mapped = Mapped::new();
            let mut scanner = sse::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
            let mut found = Vec::new();
            mapped.push(&text.as_bytes()[..split]).unwrap();
            scanner
                .advance(&mapped.source, |event| {
                    found.push(event.try_clone(&mut mapped.writer)?);
                    Ok(())
                })
                .unwrap();
            mapped.push(&text.as_bytes()[split..]).unwrap();
            scanner
                .finish(&mapped.source, |event| {
                    found.push(event.try_clone(&mut mapped.writer)?);
                    Ok(())
                })
                .unwrap();
            assert_eq!(found.len(), 1, "{newline:?}, split {split}");
            let event = &found[0];
            assert!(
                mapped
                    .source
                    .equals(event.name(&mapped.source).unwrap().unwrap(), b"surprise")
                    .unwrap()
            );
            let mut data = Vec::new();
            event
                .write_data(&mapped.source, |bytes| {
                    data.extend_from_slice(bytes);
                    Ok(())
                })
                .unwrap();
            assert_eq!(data, "{\"text\":\"你好\",\n\"unknown\":[null,0]}".as_bytes());
            assert_eq!(event.data_len(&mapped.source).unwrap(), data.len());
            assert!(event.fields()[0].comment);
            assert!(mapped.source.equals(event.fields()[3].name, b"vendor").unwrap());
            assert!(mapped.source.equals(event.fields()[3].value, b"keep").unwrap());
        }
    }
}

#[test]
fn sse_empty_data_and_metadata_records_are_distinct() {
    let mut mapped = Mapped::new();
    mapped.push(b": keepalive\n\ndata:\n\nevent: future\n\n\n").unwrap();
    let mut scanner = sse::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    let mut events = Vec::new();
    scanner
        .finish(&mapped.source, |event| {
            events.push(event.try_clone(&mut mapped.writer)?);
            Ok(())
        })
        .unwrap();
    assert_eq!(events.len(), 4);
    assert!(!events[0].has_data(&mapped.source).unwrap());
    assert!(events[1].has_data(&mapped.source).unwrap());
    assert_eq!(events[1].data_len(&mapped.source).unwrap(), 0);
    assert!(events[2].name(&mapped.source).unwrap().is_some());
    assert!(events[3].fields().is_empty());
}

#[test]
fn sse_rejects_invalid_utf8_and_does_not_flush_truncated_records() {
    for bytes in [
        b"data: {}".as_slice(),
        b"data: {}\n",
        b"data: [DONE]\r",
        b": unfinished",
        b"data: \xff\n\n",
        b"data: \xf0\x90\x80",
    ] {
        let mut mapped = Mapped::new();
        let mut scanner = sse::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
        let mut emitted = 0;
        let mut result: Result<()> = Ok(());
        for byte in bytes {
            mapped.push(&[*byte]).unwrap();
            result = scanner.advance(&mapped.source, |_| {
                emitted += 1;
                Ok(())
            });
            if result.is_err() {
                break;
            }
        }
        if result.is_ok() {
            result = scanner.finish(&mapped.source, |_| {
                emitted += 1;
                Ok(())
            });
        }
        assert!(result.is_err(), "accepted {bytes:?}");
        assert_eq!(emitted, 0);
    }
}

#[test]
fn a_scanner_over_its_limit_stays_closed() {
    let mut mapped = Mapped::new();
    mapped.push(br#"{"a":1,"b":2}"#).unwrap();
    let mut scanner = json::Scanner::new(&mut mapped.writer, 4).unwrap();
    assert!(matches!(scanner.advance(&mapped.source), Err(Error::EventTooLarge)));
    assert!(matches!(scanner.finish(&mapped.source), Err(Error::Closed)));
}

#[test]
fn poisoned_or_rebound_scanners_cannot_resume() {
    let mut original = Mapped::new();
    original.push(b"{\"a\":").unwrap();
    let mut other = Mapped::new();
    other.push(b"{\"a\":1}").unwrap();
    let mut scanner = json::Scanner::new(&mut original.writer, BUDGET as u64).unwrap();
    scanner.advance(&original.source).unwrap();
    assert!(matches!(scanner.finish(&other.source), Err(Error::Position)));
    assert!(matches!(scanner.finish(&original.source), Err(Error::Closed)));

    let mut scanner = sse::Scanner::new(&mut original.writer, BUDGET as u64).unwrap();
    scanner.advance(&original.source, |_| Ok(())).unwrap();
    assert!(matches!(
        scanner.finish(&other.source, |_| Ok(())),
        Err(Error::Position)
    ));
    assert!(matches!(
        scanner.finish(&original.source, |_| Ok(())),
        Err(Error::Closed)
    ));
}

#[test]
fn expired_sources_cannot_encode_even_empty_containers() {
    use ck_provider::codec::event::{Direction, Emitter, Kind, Scope};
    for bytes in [b"{}".as_slice(), b"[]"] {
        let clock = std::sync::Arc::new(ck_stream::ManualClock::default());
        let mut mapped = Mapped::with_clock(clock.clone());
        let source = codec_source(&mut mapped.writer, bytes);
        let document = Document::parse(&mut mapped.writer, source, BUDGET as u64).unwrap();
        clock.advance(std::time::Duration::from_secs(3601));
        mapped.store.tick().unwrap();
        let output = &mut mapped.writer;
        let before = output.committed();
        let mut emitter = Emitter::new(canonical::identity(Direction::Response));
        assert!(matches!(
            emitter.emit(
                output,
                Kind::ResponseStart,
                Scope::default(),
                |e| document.write(document.root(), e),
                |_| Ok(()),
            ),
            Err(Error::Storage(ck_stream::Error::Gone))
        ));
        assert_eq!(output.committed(), before);
    }
}

#[test]
fn sse_accepts_fragmented_initial_bom_without_changing_data() {
    let bytes = b"\xef\xbb\xbfdata: value\r\n\r\n";
    for split in 0..=bytes.len() {
        let mut mapped = Mapped::new();
        let mut scanner = sse::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
        let mut events = Vec::new();
        mapped.push(&bytes[..split]).unwrap();
        scanner
            .advance(&mapped.source, |event| {
                events.push(event.try_clone(&mut mapped.writer)?);
                Ok(())
            })
            .unwrap();
        mapped.push(&bytes[split..]).unwrap();
        scanner
            .finish(&mapped.source, |event| {
                events.push(event.try_clone(&mut mapped.writer)?);
                Ok(())
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        let mut data = Vec::new();
        events[0]
            .write_data(&mapped.source, |bytes| {
                data.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert_eq!(data, b"value");
        let foreign = Mapped::new();
        assert!(matches!(
            events[0].write_data(&foreign.source, |_| Ok(())),
            Err(Error::Position)
        ));
    }
}

#[test]
fn empty_sources_and_scanners_reject_foreign_streams() {
    let mut own = Mapped::new();
    let mut foreign = Mapped::new();
    assert!(matches!(
        own.source.push_bytes(&mut foreign.writer, b""),
        Err(Error::Position)
    ));
    let mut scanner = json::Scanner::new(&mut own.writer, BUDGET as u64).unwrap();
    foreign.push(b"{}").unwrap();
    assert!(matches!(scanner.finish(&foreign.source), Err(Error::Position)));
}

#[test]
fn scanner_metadata_competes_with_other_permits_and_releases_on_drop() {
    let mut mapped = Mapped::new();
    mapped.push(b"{\"a\":1,\"b\":2}").unwrap();
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    scanner.finish(&mapped.source).unwrap();
    drop(scanner);
    let permit = mapped.writer.reserve_metadata(4 * 1024 * 1024 - 4096).unwrap();
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    // Hundreds of tiny members exhaust shared bookkeeping before payload storage.
    let input = format!("[{}]", std::iter::repeat_n("0", 500).collect::<Vec<_>>().join(","));
    let mut source = ck_provider::codec::source::Source::new(&mut mapped.writer).unwrap();
    source.push_bytes(&mut mapped.writer, input.as_bytes()).unwrap();
    assert!(matches!(
        scanner.finish(&source),
        Err(Error::Storage(ck_stream::Error::StorageExhausted))
    ));
    drop(permit);
}

#[test]
fn incomplete_scanner_exposes_only_validated_subtrees_of_its_live_prefix() {
    let mut mapped = Mapped::new();
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    mapped.push(br#"{"first":{"text":"ready"},"later":["#).unwrap();
    scanner.advance(&mapped.source).unwrap();
    assert!(scanner.completed_node(&mapped.source, 0).unwrap().is_none());
    let root = scanner.pending_node(&mapped.source, 0).unwrap();
    let first = root.first.unwrap();
    let value = scanner.completed_node(&mapped.source, first).unwrap().unwrap();
    assert!(mapped.source.equals(value.span, br#"{"text":"ready"}"#).unwrap());
    assert!(
        scanner
            .completed_node(&mapped.source, value.next.unwrap())
            .unwrap()
            .is_none()
    );
    let mut other = codec_source(&mut mapped.writer, br#"{"first":{"text":"ready"},"later":["#);
    assert!(matches!(scanner.completed_node(&other, first), Err(Error::Position)));
    other.push_bytes(&mut mapped.writer, b"]}").unwrap();
    mapped.push(b"]}").unwrap();
    assert!(matches!(
        scanner.completed_node(&mapped.source, first),
        Err(Error::Position)
    ));
    scanner.finish(&mapped.source).unwrap();
    assert!(scanner.completed_node(&mapped.source, 0).unwrap().is_some());
}

fn codec_source(owner: &mut ck_stream::Writer, bytes: &[u8]) -> Source {
    let mut source = Source::new(owner).unwrap();
    source.push_bytes(owner, bytes).unwrap();
    source
}

#[test]
fn poisoned_scanner_cannot_publish_previously_completed_subtrees() {
    let mut mapped = Mapped::new();
    let mut scanner = json::Scanner::new(&mut mapped.writer, BUDGET as u64).unwrap();
    mapped.push(br#"{"first":"ready","#).unwrap();
    scanner.advance(&mapped.source).unwrap();
    let first = scanner.pending_node(&mapped.source, 0).unwrap().first.unwrap();
    mapped.push(br#""first":false}"#).unwrap();
    assert!(matches!(scanner.advance(&mapped.source), Err(Error::DuplicateKey)));
    assert!(matches!(
        scanner.completed_node(&mapped.source, first),
        Err(Error::Closed)
    ));
}

#[test]
fn trusted_decoder_rejects_truncated_media_records_before_projection() {
    use ck_provider::codec::{event::Kind, internal};
    use std::task::Poll;
    let valid = b"event: x_ck.data\nid: 0\ndata: {\"x_ck\":{\"v\":1,\"seq\":0,\"media_id\":\"m0\"},\"index\":0,\"offset\":0,\"bytes\":\"AQID\"}\n\n";
    for removed in [1, 2, 3, 8] {
        let mut mapped = Mapped::new();
        semantic::publish(&mut mapped.writer, Kind::Data as u32, |e| {
            e.bytes(&valid[..valid.len() - removed])
        })
        .unwrap();
        let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
        let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() else {
            panic!("missing trusted record")
        };
        assert!(matches!(
            internal::decode(&mut mapped.writer, lease),
            Err(Error::Truncated | Error::Schema)
        ));
    }
}
