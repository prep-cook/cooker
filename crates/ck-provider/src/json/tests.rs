use super::*;

fn s(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap()
}

// Cases checked against sjson.
#[test]
fn set_appends_and_replaces_like_sjson() {
    assert_eq!(
        s(try_set_str(br#"{"a":1}"#, "model", "k3").unwrap()),
        r#"{"a":1,"model":"k3"}"#
    );
    assert_eq!(
        s(try_set_str(br#"{"model":"x","a":1}"#, "model", "k3").unwrap()),
        r#"{"model":"k3","a":1}"#
    );
    assert_eq!(
        s(try_set_str(b"{}", "thinking.type", "enabled").unwrap()),
        r#"{"thinking":{"type":"enabled"}}"#
    );
    assert_eq!(
        s(try_set_str(br#"{ "a": 1 }"#, "b", "x").unwrap()),
        r#"{ "a": 1 ,"b":"x"}"#
    );
    assert_eq!(
        s(try_set_raw(br#"{"m":[{"a":1},{"b":2}]}"#, "m.1.c", "true").unwrap()),
        r#"{"m":[{"a":1},{"b":2,"c":true}]}"#
    );
    assert_eq!(s(try_set_raw(b"  ", "a.0", "1").unwrap()), r#"{"a":[1]}"#);
    assert_eq!(
        try_set_raw(br#"{"stream_options":[]}"#, "stream_options.include_usage", "true"),
        Err("cannot set array element for non-numeric key 'include_usage'".to_owned())
    );
    // Plain ASCII strings stay raw; anything that needs marshaling is HTML-escaped too.
    assert_eq!(s(try_set_str(b"{}", "a", "a<b").unwrap()), r#"{"a":"a<b"}"#);
    assert_eq!(s(try_set_str(b"{}", "a", "é<\"").unwrap()), "{\"a\":\"é\\u003c\\\"\"}");
}

/// `valid` jumps over plain string bytes; a byte that decides validity must be seen
/// wherever it sits in a long string.
#[test]
fn valid_sees_string_bytes_in_every_word_lane() {
    for at in 0..40 {
        let doc = |inner: &[u8]| {
            let mut d = b"{\"k\":\"".to_vec();
            d.extend(std::iter::repeat_n(b'x', at));
            d.extend_from_slice(inner);
            d.extend_from_slice("yyyyyyyéyyyyyyyyy\"}".as_bytes());
            d
        };
        assert!(valid(&doc(b"")), "plain, offset {at}");
        assert!(valid(&doc(b"\\n")), "escape, offset {at}");
        assert!(valid(&doc(b"\\u00e9")), "unicode escape, offset {at}");
        assert!(!valid(&doc(b"\n")), "raw newline, offset {at}");
        assert!(!valid(&doc(b"\x1f")), "raw 0x1f, offset {at}");
        assert!(!valid(&doc(b"\\x")), "bad escape, offset {at}");
        assert!(!valid(&doc(b"\"")), "early quote, offset {at}");
        assert!(valid(&doc(b"\x20\x7f")), "0x20 and 0x7f are plain, offset {at}");
    }
}

#[test]
fn delete_takes_one_neighbouring_comma() {
    let body: &[u8] = br#"{"a": 1, "b": 2, "c": 3}"#;
    let del = |b: &[u8], p: &str| s(try_delete(b, p).unwrap());
    assert_eq!(del(body, "a"), r#"{ "b": 2, "c": 3}"#);
    assert_eq!(del(body, "b"), r#"{"a": 1, "c": 3}"#);
    assert_eq!(del(body, "c"), r#"{"a": 1, "b": 2}"#);
    assert_eq!(del(br#"{"only":true}"#, "only"), "{}");
    assert_eq!(del(body, "missing"), String::from_utf8_lossy(body));
    assert_eq!(del(b"[1,2]", "-1"), "[1]");
    // Go's backward scan skips a byte after an escaped quote and leaves malformed JSON
    // for a key that itself contains one; parity keeps sjson's exact output.
    assert_eq!(del(br#"{"\"x":1,"y":2}"#, "\\\"x"), r#"{"\"x":,"y":2}"#);
    assert_eq!(
        del(br#"{"t":{"type":"x","effort":"y"}}"#, "t.effort"),
        r#"{"t":{"type":"x"}}"#
    );
}

#[test]
fn go_marshal_sorts_keys_and_picks_number_mode() {
    let v = GoValue::parse(br#"{"z":1.50,"a":{"y":"<&>","b":[true,null]},"a":2}"#).unwrap();
    assert_eq!(s(v.marshal()), r#"{"a":2,"z":1.50}"#);
    assert_eq!(
        s(canonical(br#"{"b":"\u2028x","a":1e3}"#).unwrap()),
        r#"{"a":1e3,"b":"\u2028x"}"#
    );
    let f = GoValue::parse_f64(br#"{"n":[1e3,1.50,9007199254740993,1e-7,1e21],"s":"bad\ud800"}"#).unwrap();
    assert_eq!(
        s(f.marshal()),
        r#"{"n":[1000,1.5,9007199254740992,1e-7,1e+21],"s":"bad�"}"#
    );
    assert!(GoValue::parse_f64(b"[1e400]").is_none());
    assert_eq!(quote("<&>\u{1}\u{8}"), br#""\u003c\u0026\u003e\u0001\b""#);
    // White space, empty containers, escaped quotes and backslashes in keys and
    // values, and a duplicate key inside a nested object.
    let spaced = b" { \"k\\\"q\" : [ { } , [ ] , \"a\\\\\" , -0.5e+2 ] ,\r\n\t\"o\":{\"d\":1,\"d\":[null , false]} } ";
    assert_eq!(
        s(GoValue::parse(spaced).unwrap().marshal()),
        r#"{"k\"q":[{},[],"a\\",-0.5e+2],"o":{"d":[null,false]}}"#
    );
    assert_eq!(
        s(GoValue::parse(br#"{"b":{"c":[1,{}]},"a":[]}"#)
            .unwrap()
            .encode_indented()),
        "{\n  \"a\": [],\n  \"b\": {\n    \"c\": [\n      1,\n      {}\n    ]\n  }\n}\n"
    );
    assert!(GoValue::parse(b"[1,]").is_none());
    assert!(GoValue::parse(br#"{"a":"\ud800\u"}"#).is_none());
}

/// encoding/json's nesting limit: depth 10001 is rejected; depth 10000 decodes,
/// marshals back and drops on a 2 MiB thread, whose stack the recursive versions
/// overflow in a debug build.
#[test]
fn go_value_nesting_limit_and_stack() {
    let nested = |depth: usize, leaf: &str| {
        let mut doc = "[{\"d\":".repeat(depth / 2);
        doc.push_str(leaf);
        doc.push_str(&"}]".repeat(depth / 2));
        doc
    };
    assert!(GoValue::parse(format!("[{}]", nested(10_000, "1")).as_bytes()).is_none());
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let doc = nested(10_000, "\"leaf\"");
            let depth_of = |v: &GoValue| {
                let (mut depth, mut v) = (0, v);
                loop {
                    v = match v {
                        GoValue::Array(items) => &items[0],
                        GoValue::Object(map) => &map["d"],
                        _ => return depth,
                    };
                    depth += 1;
                }
            };
            let value = GoValue::parse(doc.as_bytes()).expect("depth 10000 decodes");
            assert_eq!(depth_of(&value), 10_000);
            let f = GoValue::parse_f64(doc.as_bytes()).expect("depth 10000 decodes");
            assert_eq!(depth_of(&f), 10_000);
            assert_eq!(value.marshal(), doc.as_bytes());
        })
        .unwrap()
        .join()
        .unwrap();
}

// The string scans jump to the next quote and count the backslashes before it: an
// odd run escapes the quote, an even run is escaped backslashes and ends the string.
#[test]
fn lookups_skip_strings_with_backslash_runs() {
    let tricky = [
        "",
        "\\",
        "\\\\",
        "\"",
        "\\\"",
        "a\\\\\"}{][",
        "x".repeat(70_000).as_str(),
    ]
    .map(String::from);
    for (i, a) in tricky.iter().enumerate() {
        for b in &tricky[i..] {
            let doc = serde_json::json!({
                "skip": {"s": a, "nested": [a, {"t": b}]},
                "plain": a,
                "want": b,
            })
            .to_string();
            let got = get(doc.as_bytes(), "want");
            assert_eq!(got.str(), b.as_str(), "{doc:.200}");
            assert_eq!(get(doc.as_bytes(), "skip.nested.1.t").str(), b.as_str());
            assert!(!get(doc.as_bytes(), "missing").exists());
            // Unterminated documents end the scan without a match.
            let cut = &doc.as_bytes()[..doc.len() - b.len().min(3) - 3];
            assert!(!get(cut, "absent").exists());
        }
    }
}

/// An index far past an array's end is refused and the document stays as it was; the padding
/// sjson writes for a near one stays.
#[test]
fn an_edit_pads_an_array_by_a_few_elements_at_most() {
    for (doc, path) in [
        (r#"{"a":[1]}"#, "a.999999999"),
        (r#"{"a":[]}"#, "a.999999999.b"),
        ("{}", "properties.999999999"),
        ("", "999999999"),
        (r#"{"a":[1]}"#, "a.1.999999999"),
        (r#"{"a":{}}"#, "a.b.17"),
    ] {
        let mut out = doc.as_bytes().to_vec();
        assert!(!set_raw(&mut out, path, "1"), "{path}");
        assert_eq!(s(out), doc, "{path}");
        assert!(try_set_raw(doc.as_bytes(), path, "1").is_err(), "{path}");
    }
    for (doc, path, want) in [
        (r#"{"a":[1]}"#, "a.3", r#"{"a":[1,null,null,7]}"#),
        ("{}", "a.2", r#"{"a":[null,null,7]}"#),
    ] {
        let mut out = doc.as_bytes().to_vec();
        assert!(set_raw(&mut out, path, "7"), "{path}");
        assert_eq!(s(out), want, "{path}");
    }
}

#[test]
fn too_deep_counts_open_containers_outside_strings() {
    let nested = |n: usize| "[".repeat(n) + &"]".repeat(n);
    assert!(!too_deep(nested(MAX_NESTING).as_bytes()));
    assert!(too_deep(nested(MAX_NESTING + 1).as_bytes()));
    let brackets = "[".repeat(MAX_NESTING + 1);
    // Siblings, strings, escaped quotes and text that is not JSON.
    assert!(!too_deep(format!("[{}]", ["[{}]"; 1000].join(",")).as_bytes()));
    assert!(!too_deep(format!(r#"{{"a":"{brackets}"}}"#).as_bytes()));
    assert!(!too_deep(format!(r#"["\"{brackets}"]"#).as_bytes()));
    assert!(too_deep(format!(r#"["\\",{brackets}"#).as_bytes()));
    for text in ["", "]", "\"", "\"\\", "]]]["] {
        assert!(!too_deep(text.as_bytes()), "{text}");
    }
}
