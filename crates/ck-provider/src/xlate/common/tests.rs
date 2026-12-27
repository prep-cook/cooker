//! Tests of the shared translation helpers.

use super::*;

#[test]
fn rfc3339_matches_go_unix_seconds() {
    assert_eq!(parse_rfc3339_unix(b"1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339_unix(b"2025-01-01T00:00:00.123456789123Z"),
        Some(1735689600)
    );
    assert_eq!(parse_rfc3339_unix(b"2024-02-29T23:59:59+01:30"), Some(1709245799));
    assert_eq!(parse_rfc3339_unix(b"2025-01-01T00:00:00+24:00"), Some(1735603200));
    assert_eq!(parse_rfc3339_unix(b"2025-01-01T00:00:00.Z"), None);
    assert_eq!(parse_rfc3339_unix(b"0001-01-01T00:00:00Z"), Some(-62135596800));
    assert_eq!(parse_rfc3339_unix(b"2023-02-29T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_unix(b"2025-01-01T1:02:03,5-00:00"), Some(1735693323));
    assert_eq!(parse_rfc3339_unix(b"2025-01-01 00:00:00Z"), None);
    assert_eq!(parse_rfc3339_unix(b"2025-01-01T00:00:00"), None);
}

#[test]
fn protobuf_timestamps_are_strict_rfc3339() {
    assert_eq!(parse_rfc3339_strict(b"2024-02-29T23:59:59.5+01:30"), Some(1709245799));
    for text in [
        "2025-02-31T00:00:00Z",
        "2025-01-01T1:02:03Z",
        "2025-01-01T00:00:00,5Z",
        "2025-01-01T00:00:00+24:00",
    ] {
        assert_eq!(parse_rfc3339_strict(text.as_bytes()), None, "{text}");
    }
}

#[test]
fn trim_space_follows_go_unicode_rules() {
    assert_eq!(trim_space(" \u{a0}x\u{2003}\n".as_bytes()), b"x");
    // Invalid bytes are not whitespace and stop trimming.
    assert_eq!(trim_space(b" \xff "), b"\xff");
    assert_eq!(trim_space(b"   "), b"");
}

#[test]
fn sanitize_counts_runes_not_bytes() {
    assert_eq!(sanitize_claude_tool_id("é.b\u{ff}".as_bytes()), b"__b_");
    assert_eq!(sanitize_claude_tool_id(b"\xff\xfe"), b"__");
    assert!(sanitize_claude_tool_id(b"").starts_with(b"toolu_"));
}
