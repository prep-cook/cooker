//! Tests of the shared translation helpers.

use super::*;

#[test]
fn rfc3339_formats_like_go_in_utc() {
    assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_rfc3339_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    assert_eq!(format_rfc3339_utc(-1), "1969-12-31T23:59:59Z");
    assert_eq!(format_rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(format_rfc3339_utc(253_402_300_800), "10000-01-01T00:00:00Z");
    assert_eq!(format_rfc3339_utc(-62_167_219_201), "-0001-12-31T23:59:59Z");
}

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
fn is_http_url_follows_go_url_parse() {
    // Expectations recorded from Go's common.IsHTTPURL at v8.0.35 (go 1.26).
    for (url, want) in [
        ("https://[broken", false),
        ("https://ex%zzample.com/", false),
        ("https://ex%41mple.com/", false),
        ("https://example.com:80a/", false),
        ("https://[::1]:x/", false),
        ("https://a:b:c/", false),
        ("https://exa mple.com", false),
        ("https://[1.2.3.4]/", false),
        ("https://[::1%25]/", false),
        ("https://example.com/%zz", false),
        ("https://example.com/a#%zz", false),
        ("https://us er@example.com/", false),
        ("https://user@/", false),
        ("https:///path", false),
        ("https:example.com", false),
        ("ftp://example.com", false),
        ("http://user:pa%20ss@example.com/x", true),
        ("https://[::1]:8443/a", true),
        ("https://[::1%25en0]/", true),
        ("https://example.com:/", true),
        ("https://example.com/?%zz", true),
        ("https://ex<ample.com", true),
        ("  HTTPS://Example.com/a.png  ", true),
        ("https://例子.测试/图.png", true),
    ] {
        assert_eq!(is_http_url(url.as_bytes()), want, "{url}");
    }
    // A Claude turn whose only part is an unparseable image URL empties and is
    // refused, as Go's claudeImageInputPart drops it; a valid IPv6 URL is sent.
    let codex = |url: &str| {
        let body = format!(
            r#"{{"model":"m","max_tokens":10,"messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"url","url":"{url}"}}}}]}}]}}"#
        );
        let ctx = crate::xlate::RequestCtx {
            model: "m",
            stream: false,
            tool_search: false,
        };
        crate::xlate::translate_request(
            crate::format::Format::Claude,
            crate::format::Format::Codex,
            &ctx,
            body.as_bytes(),
        )
    };
    for url in ["https://[broken", "https://[::1%25]/a.png"] {
        assert_eq!(codex(url).unwrap_err().0, "unsupported content part: image", "{url}");
    }
    assert!(codex("https://[::1]:8443/a.png").is_ok());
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
    assert_eq!(sanitize_claude_function_name("é.b\u{ff}".as_bytes()), b"__b_");
    assert_eq!(sanitize_claude_function_name(b"\xff\xfe"), b"__");
    assert_eq!(sanitize_claude_function_name(&[b'a'; 70]).len(), 64);
    let id = sanitize_claude_tool_id(b"");
    assert!(id.starts_with(b"toolu_"));
}
