use super::*;

/// Plain numbers that are no model name, alias or exclusion cost one step each: 16
/// times the entries must cost far less than 256 times the time (a search from the
/// root per number). Both sizes run in this process, so the ratio does not depend on
/// the machine.
#[test]
fn yaml_literals_scale_linearly() {
    let time = |n: usize| {
        let params: Vec<String> = (0..n).map(|i| format!("k{i}: 1.50")).collect();
        let text = format!(
            "x: &a 1\nrequests: {{payload: {{override: [{{models: [{{name: 0x1F}}], params: {{{}}}}}]}}}}\n",
            params.join(", ")
        );
        (0..3)
            .map(|_| {
                let start = std::time::Instant::now();
                let doc = config_value(&text).unwrap();
                let rule = &doc["requests"]["payload"]["override"][0];
                assert_eq!(rule["models"][0]["name"], Value::from("0x1F"));
                assert_eq!(rule["params"][format!("k{}", n - 1).as_str()], Value::from(1.5));
                start.elapsed()
            })
            .min()
            .unwrap()
    };
    let (small, large) = (time(1000), time(16000));
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-9);
    assert!(
        ratio < 64.0,
        "16x the entries took {ratio:.0}x the time ({small:?} to {large:?})"
    );
}

/// The aliases of an anchored list of numbers count toward the alias limit only where
/// they land in a model name, alias or exclusion. (yaml.v3 refuses this many aliases
/// as excessive aliasing; the limit here is the copies they make.)
#[test]
fn unused_number_aliases_do_not_expand_too_far() {
    let numbers: Vec<String> = (0..1024).map(|i| i.to_string()).collect();
    let text = format!(
        "a: &l [{}]\nb: [{}]\noauth: {{excluded-models: {{c: *l}}}}\n",
        numbers.join(", "),
        vec!["*l"; 1024].join(", ")
    );
    let doc = config_value(&text).unwrap();
    assert_eq!(doc["b"][1023][1023], Value::from(1023));
    assert_eq!(doc["oauth"]["excluded-models"]["c"][7], Value::from("7"));
}

/// Aliases whose copies no string setting keeps are bounded too: 2,048 aliases of a
/// 2,049-number anchor outside any string setting visit just over the limit and are
/// refused, where each would otherwise copy the whole anchor. Go refuses such a file
/// as excessive aliasing.
#[test]
fn dropped_alias_copies_are_bounded() {
    let numbers = vec!["0"; 2049].join(", ");
    let text = format!("x: &x [{numbers}]\nzz-ignored: [{}]\n", vec!["*x"; 2048].join(", "));
    let err = config_value(&text).unwrap_err();
    assert_eq!(err.to_string(), "config YAML aliases expand too far");
}

/// Only alias copies count toward the alias limit: a list of more numbers than that,
/// anchored (so kept for its aliases) or an exclusion list, loads as in Go.
#[test]
fn written_numbers_do_not_count_toward_the_alias_limit() {
    let numbers = vec!["0"; (1 << 20) + 1].join(", ");
    let doc = config_value(&format!(
        "x: &l [{numbers}]
oauth: {{excluded-models: {{c: [{numbers}]}}}}
"
    ))
    .unwrap();
    assert_eq!(doc["x"][1 << 20], Value::from(0));
    assert_eq!(doc["oauth"]["excluded-models"]["c"][1 << 20], Value::from("0"));
}

/// yaml.v3 (v8.0.35) reads a plain integer beyond int64 and uint64 as a float when it
/// is decimal and as text otherwise, and a string setting as its text; serde_yaml_ng
/// refused one that fits 128 bits, failing the load.
#[test]
fn integers_beyond_64_bits_read_as_in_go() {
    let token = "123456789012345678901234567890";
    let cfg = Config::parse(&format!("server:\n  github-token: {token}\n")).unwrap();
    assert_eq!(cfg.document["server"]["github-token"].as_str(), Some(token));
    let any = yaml_value("x: [18446744073709551616, -9223372036854775809, 0x1FFFFFFFFFFFFFFFFF]\n").unwrap();
    let want: Vec<Value> = vec![
        1.8446744073709552e19.into(),
        (-9.223372036854776e18).into(),
        "0x1FFFFFFFFFFFFFFFFF".into(),
    ];
    assert_eq!(any["x"].as_sequence().unwrap(), &want);
    // Any number of them, read in one pass; marks after a BOM still line up.
    let many = yaml_value(&format!("x: [{}]\n", vec!["-18446744073709551616"; 100].join(", "))).unwrap();
    assert!(
        many["x"]
            .as_sequence()
            .unwrap()
            .iter()
            .all(|v| v.as_f64() == Some(-1.8446744073709552e19))
    );
    // An anchored one keeps its anchor, on its line or the line above.
    for text in [
        "a: &n 18446744073709551616\nb: *n\n",
        "a: &n\n  18446744073709551616\nb: *n\n",
    ] {
        let anchored = yaml_value(text).unwrap();
        assert_eq!(anchored["b"].as_f64(), Some(1.8446744073709552e19), "{text}");
    }
    // Integers serde_yaml_ng reads are read the same beside one it refuses: past
    // f64's range the text, as in Go, and a decimal with a leading zero.
    let huge = format!("1{}", "0".repeat(400));
    for other in [huge.as_str(), "01000000000000000000000"] {
        let both = yaml_value(&format!("x: [18446744073709551616, {other}]\n")).unwrap();
        assert_eq!(
            both["x"][1],
            yaml_value(&format!("x: {other}\n")).unwrap()["x"],
            "{other}"
        );
    }
    assert_eq!(
        yaml_value(&format!("x: {huge}\n")).unwrap()["x"].as_str(),
        Some(huge.as_str())
    );
    let bom = yaml_value("\u{feff}a: [0x1FFFFFFFFFFFFFFFFF, x]\n").unwrap();
    assert_eq!(bom["a"], yaml_value("['0x1FFFFFFFFFFFFFFFFF', x]").unwrap());
    // Go: cannot unmarshal !!float into int.
    assert!(Config::parse("routing: {retry: {request-retry: 18446744073709551616}}\n").is_err());
}

/// yaml.v3 (v3.0.1, Go 1.26.4) drops a plain number's underscores before resolving
/// it and reads a leading zero as octal (or decimal, failing that); serde_yaml_ng
/// read each of these as text.
#[test]
fn underscore_numbers_read_as_in_go() {
    let go: [(&str, Value); 20] = [
        ("1_000", 1000.into()),
        ("+_1", 1.into()),
        ("-1_000", (-1000).into()),
        ("1__0", 10.into()),
        ("1_", 1.into()),
        ("0_x1F", 31.into()),
        ("-0x1_F", (-31).into()),
        ("007_1", 57.into()),
        ("-0b1_0", (-2).into()),
        ("18_446_744_073_709_551_615", u64::MAX.into()),
        ("1_0.5", 10.5.into()),
        ("1_0e1_0", 1e11.into()),
        ("1._5", 1.5.into()),
        (".5_0", 0.5.into()),
        ("-.5_0", (-0.5).into()),
        ("1_000_000_000_000_000_000_000", 1e21.into()),
        ("_1", "_1".into()),
        (".5_", ".5_".into()),
        ("._5", "._5".into()),
        ("0x1_FFFF_FFFF_FFFF_FFFF_FF", "0x1_FFFF_FFFF_FFFF_FFFF_FF".into()),
    ];
    let leading_zero: [(&str, Value); 10] = [
        ("007", 7.into()),
        ("-007", (-7).into()),
        ("00", 0.into()),
        ("08", 8.0.into()),
        ("09.5", 9.5.into()),
        ("07e1", 70.0.into()),
        ("01000000000000000000000", 9223372036854775808u64.into()),
        ("01777777777777777777777", u64::MAX.into()),
        ("02000000000000000000000", 2e21.into()),
        ("0111111111111111111111111", 1.1111111111111111e23.into()),
    ];
    // Go's last resort reads a sign after `0b` or `0o`.
    let signed: [(&str, Value); 7] = [
        ("0b_-1", (-1).into()),
        ("0o_+17", 15.into()),
        ("0o_-7", (-7).into()),
        ("0b-1", (-1).into()),
        ("0o+17", 15.into()),
        ("+0b-1", "+0b-1".into()),
        (
            "0b+1111111111111111111111111111111111111111111111111111111111111111",
            "0b+1111111111111111111111111111111111111111111111111111111111111111".into(),
        ),
    ];
    // Go's text: beyond 64 bits, or a `+` past int64.
    let zeros = "0".repeat(64);
    let wide = [
        "0o2000000000000000000000".to_owned(),
        "+0o2000000000000000000000".to_owned(),
        format!("-0b1{zeros}"),
        "+0o1000000000000000000000".to_owned(),
        "+0b1_000000000000000000000000000000000000000000000000000000000000000".to_owned(),
    ];
    let wide: Vec<(&str, Value)> = wide.iter().map(|t| (t.as_str(), Value::from(t.as_str()))).collect();
    // Upper-case prefixes, which Go's ParseInt takes, and a `+` past int64, which its
    // ParseUint does not, so a decimal one is a float and any other text.
    let prefixes: [(&str, Value); 16] = [
        ("0X1F", 31.into()),
        ("-0X1F", (-31).into()),
        ("+0X1F", 31.into()),
        ("0O17", 15.into()),
        ("0B10", 2.into()),
        ("-0B10", (-2).into()),
        ("0X", "0X".into()),
        ("0O8", "0O8".into()),
        ("0B2", "0B2".into()),
        ("0X8000000000000000", (1u64 << 63).into()),
        ("0XFFFFFFFFFFFFFFFF", u64::MAX.into()),
        ("0X10000000000000000", "0X10000000000000000".into()),
        ("+9223372036854775807", i64::MAX.into()),
        ("+9223372036854775808", 9223372036854775808f64.into()),
        ("+18446744073709551615", 18446744073709551615f64.into()),
        ("+0x8000000000000000", "+0x8000000000000000".into()),
    ];
    let go = go
        .into_iter()
        .chain(leading_zero)
        .chain(signed)
        .chain(wide)
        .chain(prefixes)
        .collect::<Vec<_>>();
    let list = go.iter().map(|(text, _)| *text).collect::<Vec<_>>().join(", ");
    let any = yaml_value(&format!("x: [{list}]\n")).unwrap();
    for ((text, want), got) in go.iter().zip(any["x"].as_sequence().unwrap()) {
        assert_eq!(got, want, "{text}");
    }
    // Without an underscore in the file too.
    assert_eq!(yaml_value("x: 007\n").unwrap()["x"], Value::from(7));
    assert_eq!(yaml_value("x: 0X1F\n").unwrap()["x"], Value::from(31));
    assert_eq!(
        yaml_value("x: +9223372036854775808\n").unwrap()["x"],
        Value::from(9223372036854775808f64)
    );
    assert_eq!(
        yaml_value("x: 9223372036854775808\n").unwrap()["x"],
        Value::from(1u64 << 63)
    );
    let cfg = Config::parse("server: {github-token: 0X1F}\nrouting: {retry: {request-retry: 0X1F}}\n").unwrap();
    assert_eq!(cfg.document["server"]["github-token"].as_str(), Some("0X1F"));
    assert_eq!(cfg.routing.retry.request_retry, 31);
    assert_eq!(yaml_value("007").unwrap(), Value::from(7));
    // A string setting keeps the text, an int setting gets the number, and a key
    // stays text, as yaml.v3 reads it into a string-keyed map.
    let cfg = Config::parse(
        "server: {github-token: 1_000}\nrouting: {retry: {request-retry: 1_0}}\n\
             oauth: {excluded-models: {1_0: [a], 007: [b]}}\n",
    )
    .unwrap();
    assert_eq!(cfg.document["server"]["github-token"].as_str(), Some("1_000"));
    assert_eq!(cfg.routing.retry.request_retry, 10);
    assert!(cfg.document["oauth"]["excluded-models"].get("1_0").is_some());
    assert!(cfg.document["oauth"]["excluded-models"].get("007").is_some());
    let key = yaml_value(&format!("0o2000000000000000000000: a\n-0b1{zeros}: b\n")).unwrap();
    assert_eq!(key["0o2000000000000000000000"], Value::from("a"));
    assert_eq!(key[format!("-0b1{zeros}").as_str()], Value::from("b"));
}

/// yaml.v3 reads a plain timestamp in an untyped value as a `time.Time`, which Go
/// marshals as RFC 3339 text (recorded with yaml.v3 v3.0.1 and Go 1.26.4); a string
/// setting and a mapping key keep the text.
#[test]
fn plain_timestamps_read_as_in_go() {
    let go = [
        ("2001-12-14", Some("2001-12-14T00:00:00Z")),
        ("2001-1-2", Some("2001-01-02T00:00:00Z")),
        ("2001-12-14 21:59:43.10", Some("2001-12-14T21:59:43.1Z")),
        ("2001-12-14T21:59:43.10-05:00", Some("2001-12-14T21:59:43.1-05:00")),
        ("2001-12-14t21:59:43,5+00:60", Some("2001-12-14T21:59:43.5+01:00")),
        (
            "2001-12-14T21:59:43.123456789123Z",
            Some("2001-12-14T21:59:43.123456789Z"),
        ),
        ("2001-12-14T21:59:43-00:00", Some("2001-12-14T21:59:43Z")),
        ("2004-2-29   1:2:3", Some("2004-02-29T01:02:03Z")),
        ("0001-01-01", Some("0001-01-01T00:00:00Z")),
        ("2001-12-14 21:59:43.10 -5", None),
        ("2001-12-14x", None),
        ("2001-02-29", None),
        ("2001-12-14t21:59:43.10z", None),
        ("2001-12-14 21:59:43.10Z", None),
        ("2001-12-14T24:00:00Z", None),
        ("2001-12-14 \t21:59:43", None),
    ];
    // A block list: a flow one would split `43,5` at the comma.
    let list: String = go.iter().map(|(text, _)| format!("  - {text}\n")).collect();
    let any = yaml_value(&format!("x:\n{list}  - '2001-12-14'\n")).unwrap();
    let json = serde_json::to_value(AsJson(&any)).unwrap();
    for (i, (text, want)) in go.iter().enumerate() {
        let tagged = matches!(&any["x"][i], Value::Tagged(t) if t.tag == TIMESTAMP_TAG);
        assert_eq!(tagged, want.is_some(), "{text}");
        assert_eq!(json["x"][i], want.unwrap_or(text), "{text}");
    }
    assert_eq!(any["x"][go.len()], Value::from("2001-12-14"));
    // Written back plain, as yaml.v3 writes a `time.Time`, and read back the same.
    let text = yaml_string(&any).unwrap();
    assert!(text.contains("\n- 2001-12-14T00:00:00Z\n"), "{text}");
    assert_eq!(yaml_value(&text).unwrap(), any, "{text}");
    let cfg =
        Config::parse("server: {github-token: 2001-12-14}\noauth: {excluded-models: {2001-12-14: [a]}}\n").unwrap();
    assert_eq!(cfg.document["server"]["github-token"].as_str(), Some("2001-12-14"));
    assert!(cfg.document["oauth"]["excluded-models"].get("2001-12-14").is_some());
    // Folded over lines, under a `%TAG !` directive, and inside a local tag, which
    // Go's `any` prints as its value (all recorded with yaml.v3).
    for (text, want) in [
        (
            "x: 2001-12-14\n  21:59:43\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: [2001-12-14\n  21:59:43]\n",
            serde_json::json!({"x": ["2001-12-14T21:59:43Z"]}),
        ),
        // Anchored too, with the anchor on the scalar's line or its own.
        (
            "x: &a 2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: &a\n  2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: &a # c\n  # d\n  2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: &a\u{2028}  2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: &a\n  # c\n  2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: &a\u{2029}  2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: &a\u{85}  2001-12-14\n  21:59:43\ny: *a\n",
            serde_json::json!({"x": "2001-12-14T21:59:43Z", "y": "2001-12-14T21:59:43Z"}),
        ),
        (
            "x: [&a 2001-12-14\n  21:59:43, *a]\n",
            serde_json::json!({"x": ["2001-12-14T21:59:43Z", "2001-12-14T21:59:43Z"]}),
        ),
        (
            "%TAG ! tag:example.com,2000:\n---\nx: 2001-12-14\n",
            serde_json::json!({"x": "2001-12-14T00:00:00Z"}),
        ),
        (
            "x: !y {at: 2001-12-14}\n",
            serde_json::json!({"x": {"at": "2001-12-14T00:00:00Z"}}),
        ),
    ] {
        let json = serde_json::to_value(AsJson(&yaml_value(text).unwrap())).unwrap();
        assert_eq!(json, want, "{text}");
    }
    let directive = yaml_value("%TAG ! tag:example.com,2000:\n---\nx: 2001-12-14\n").unwrap();
    assert!(
        matches!(&directive["x"], Value::Tagged(t) if t.tag == TIMESTAMP_TAG),
        "{directive:?}"
    );
    // A string key that reads as a timestamp is quoted, as Go's Marshal quotes it.
    let key = yaml_string(&yaml_value("{'2001-12-14': a}").unwrap()).unwrap();
    assert_eq!(key, "\"2001-12-14\": a\n");
    // Go cannot marshal an offset of 24 hours or more as JSON. The config decode
    // refuses it; a reader of other settings, such as discovery's, still parses.
    let wide = "x: 2001-12-14T21:59:43+24:00\n";
    let err = yaml_value(wide).unwrap_err();
    assert!(format!("{err:#}").contains("24 hours"), "{err:#}");
    assert!(config_value(wide).is_err() && parse_yaml(wide).is_ok());
}

/// yaml.v3 skips a leading BOM; serde_yaml_ng and libyaml read it as part of the
/// first line, so a second top-level key failed the load.
#[test]
fn a_leading_bom_is_skipped() {
    let cfg = Config::parse(
        "\u{feff}server: {github-token: !!binary dG9r}\nrouting: {retry: {request-retry: 3}}\n\
             x: [18446744073709551616, 007]\n",
    )
    .unwrap();
    assert_eq!(cfg.document["server"]["github-token"].as_str(), Some("tok"));
    assert_eq!(cfg.routing.retry.request_retry, 3);
    let x = yaml_value("\u{feff}a: b\nx: [18446744073709551616, 007]\n").unwrap();
    assert_eq!(x["x"], yaml_value("[1.8446744073709552e19, 7]").unwrap());
}

/// A string that would read back as a number when written plain is double-quoted
/// where a write re-emits it, as yaml.v3 quotes it, so it stays that string.
#[test]
fn re_emitted_strings_read_back_as_strings() {
    let strings = [
        "1_000",
        "0_7",
        "0_8",
        "1_0.5",
        "0x_1F",
        ".5_0",
        "007",
        "0b-1",
        "0o+17",
        "0X1F",
        "0O17",
        "+9223372036854775808",
        "18446744073709551616",
        "-18446744073709551616",
        "2001-12-14",
        "2001-12-14 21:59:43.10",
    ];
    let value = Value::Sequence(strings.iter().map(|s| Value::from(*s)).collect());
    let text = yaml_string(&value).unwrap();
    assert_eq!(parse_yaml(&text).unwrap(), value, "{text}");
    // String keys too, which Go would otherwise read as numbers.
    let keys = yaml_value("{'1_000': a, '007': b, 7: c}").unwrap();
    let text = yaml_string(&keys).unwrap();
    assert_eq!(text, "\"1_000\": a\n'007': b\n7: c\n");
    assert_eq!(parse_yaml(&text).unwrap(), keys, "{text}");
    assert_eq!(
        yaml_string(&yaml_value("[7, 1000, 0.5]").unwrap()).unwrap(),
        "- 7\n- 1000\n- 0.5\n"
    );
}
