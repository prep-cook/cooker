use super::go_parse_float;

/// Expectations from Go 1.26 strconv.ParseFloat (value, error?).
#[test]
fn parse_float_matches_go_strconv() {
    let ok = |s: &str, want: f64| {
        let got = go_parse_float(s.as_bytes()).unwrap_or_else(|_| panic!("{s} should parse"));
        assert!(got == want || (got.is_nan() && want.is_nan()), "{s}: {got} != {want}");
        assert_eq!(got.is_sign_negative(), want.is_sign_negative(), "{s} sign");
    };
    let err = |s: &str, value: f64| assert_eq!(go_parse_float(s.as_bytes()), Err(value), "{s}");
    ok("1_000", 1000.0);
    ok("1_000.5", 1000.5);
    ok("1e1_0", 1e10);
    ok("0x1p4", 16.0);
    ok("0X1.8P1", 3.0);
    ok("0x_1p0", 1.0);
    ok("0x.8p1", 1.0);
    ok("-0x1p-1074", -5e-324);
    ok("0x1.fffffffffffffp1023", f64::MAX);
    err("0x1.fffffffffffff8p1023", f64::INFINITY);
    ok("0x1.00000000000008p0", 1.0);
    ok("0x1.00000000000018p0", 1.0000000000000004);
    ok("inf", f64::INFINITY);
    ok("+Inf", f64::INFINITY);
    ok("-infinity", f64::NEG_INFINITY);
    ok("NaN", f64::NAN);
    // math.NaN() is 0x7FF8000000000001 (Go 1.26 prints 9221120237041090561).
    assert_eq!(go_parse_float(b"nAn").map(f64::to_bits), Ok(9221120237041090561));
    ok("1e-400", 0.0);
    ok("1.", 1.0);
    ok(".5", 0.5);
    ok("-0", -0.0);
    ok("1E5", 100000.0);
    err("1__0", 0.0);
    err("_1", 0.0);
    err("0x10", 0.0);
    err("0x1p", 0.0);
    err("+nan", 0.0);
    err("1e400", f64::INFINITY);
    err("-1e400", f64::NEG_INFINITY);
    err("0x1p1024", f64::INFINITY);
    err("  1", 0.0);
    err("1e", 0.0);
    err("+", 0.0);
    err("0b101", 0.0);
    err("infx", 0.0);
    err("1e_5", 0.0);
}
