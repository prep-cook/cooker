//! Server-side helpers for the bodies CLIProxyAPI builds itself (error envelopes, model
//! lists): Go struct-ordered objects ([`Obj`]), status texts and durations. Go's JSON
//! encoding itself comes from `ck_provider::json`.

use serde_json::Value;

/// A Go JSON string literal (`json.Marshal(string)`).
pub fn string(s: &str) -> String {
    String::from_utf8(ck_provider::json::quote(s)).expect("valid UTF-8 in, valid UTF-8 out")
}

/// sjson's string encoding: plain quoting unless a byte needs escaping, then
/// `json.Marshal` (which also HTML-escapes).
pub fn sjson_string(s: &str) -> String {
    if s.bytes()
        .any(|b| !(b' '..=0x7f).contains(&b) || b == b'"' || b == b'\\')
    {
        string(s)
    } else {
        format!("\"{s}\"")
    }
}

/// `json.Marshal` of a value decoded into `map[string]any`: object keys sorted, and a
/// float written as Go writes a float64 (`1`, `-0`, `100000000000000000000`, `1e+21`).
pub fn sorted(v: &Value) -> String {
    use ck_provider::json::GoValue;
    fn go(v: &Value) -> GoValue {
        match v {
            Value::Number(n) if n.is_f64() => GoValue::Number(
                n.as_f64()
                    .and_then(ck_provider::json::json_float)
                    .unwrap_or_else(|| n.to_string()),
            ),
            Value::Array(items) => GoValue::Array(items.iter().map(go).collect()),
            Value::Object(map) => GoValue::Object(map.iter().map(|(k, v)| (k.clone(), go(v))).collect()),
            other => GoValue::from_json(other),
        }
    }
    String::from_utf8(go(v).marshal()).expect("valid UTF-8 in, valid UTF-8 out")
}

/// An ordered object, for Go structs: fields render in insertion order.
#[derive(Default)]
pub struct Obj(String);

impl Obj {
    pub fn new() -> Self {
        Self::default()
    }

    /// A field whose value is already JSON.
    pub fn raw(mut self, key: &str, json: &str) -> Self {
        self.0.push(if self.0.is_empty() { '{' } else { ',' });
        self.0.push_str(&string(key));
        self.0.push(':');
        self.0.push_str(json);
        self
    }

    pub fn str(self, key: &str, value: &str) -> Self {
        let value = string(value);
        self.raw(key, &value)
    }

    pub fn finish(mut self) -> String {
        if self.0.is_empty() {
            self.0.push('{');
        }
        self.0.push('}');
        self.0
    }
}

/// gjson `Result.String()` for a decoded value: strings verbatim, other scalars as
/// their JSON text, objects and arrays as compact JSON, null or missing as empty.
pub fn gjson_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Go `strings.TrimSpace`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace())
}

/// Go `http.StatusText`.
pub fn status_text(status: u16) -> &'static str {
    match status {
        499 => "",
        _ => axum::http::StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_and_maps_match_go_marshal() {
        // Values checked against Go 1.26 json.Marshal.
        assert_eq!(
            string("a<b>&\"\u{2028}\u{1}"),
            r#""a\u003cb\u003e\u0026\"\u2028\u0001""#
        );
        let v: Value = serde_json::from_str(r#"{"z":1,"a":{"y":[true,null],"b":"x"}}"#).unwrap();
        assert_eq!(sorted(&v), r#"{"a":{"b":"x","y":[true,null]},"z":1}"#);
        assert_eq!(sjson_string("q\"é"), r#""q\"é""#);
        assert_eq!(sjson_string("plain <b>"), r#""plain <b>""#);
        assert_eq!(
            Obj::new().str("message", "m").str("type", "t").finish(),
            r#"{"message":"m","type":"t"}"#
        );
    }

    #[test]
    fn gjson_string_matches_result_string() {
        let v: Value = serde_json::from_str(r#"{"a":"x","b":5,"c":true,"d":null,"e":{"k":1}}"#).unwrap();
        let get = |k| gjson_string(v.get(k));
        assert_eq!(
            (get("a"), get("b"), get("c"), get("d")),
            ("x".into(), "5".into(), "true".into(), String::new())
        );
        assert_eq!(get("e"), r#"{"k":1}"#);
        assert_eq!(get("missing"), "");
    }
}
