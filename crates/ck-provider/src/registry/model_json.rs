//! Writing a model as Go writes it.

use super::*;

/// How Go's `ModelInfo` and `ThinkingSupport` fields decode.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Text,
    Int,
    Flag,
    List,
    Thinking,
    Config,
    Native,
}

/// `ModelInfo`'s JSON fields: name, kind, `omitempty`.
pub(super) const MODEL: [(&str, Kind, bool); 22] = [
    ("id", Text, false),
    ("object", Text, false),
    ("created", Int, false),
    ("owned_by", Text, false),
    ("type", Text, false),
    ("display_name", Text, true),
    ("name", Text, true),
    ("version", Text, true),
    ("description", Text, true),
    ("inputTokenLimit", Int, true),
    ("outputTokenLimit", Int, true),
    ("supportedGenerationMethods", List, true),
    ("context_length", Int, true),
    ("max_completion_tokens", Int, true),
    ("supported_parameters", List, true),
    ("supportedInputModalities", List, true),
    ("supportedOutputModalities", List, true),
    ("supports_web_search", Flag, true),
    ("thinking", Thinking, true),
    ("config", Config, true),
    // Decoded (and type-checked) only.
    ("native_capabilities", Native, true),
    ("support_configuration_update", Flag, true),
];

/// `ThinkingSupport`'s JSON fields.
pub(super) const THINKING: [(&str, Kind, bool); 6] = [
    ("min", Int, true),
    ("max", Int, true),
    ("zero_allowed", Flag, true),
    ("dynamic_allowed", Flag, true),
    ("disable_type", Text, true),
    ("levels", List, true),
];

/// `raw` for typed deserialisation, with `-0` as 0 in its integer fields and `thinking`'s:
/// Go reads that integer literal as 0, serde as the float `-0.0`. `raw` itself keeps it.
/// A refresh refuses `-0.0` itself by its text (`check_catalog_members`).
pub(crate) fn go_integers(raw: &Map<String, Value>) -> Map<String, Value> {
    fn zero(obj: &mut Map<String, Value>, fields: &[(&'static str, Kind, bool)]) {
        for (name, kind, _) in fields {
            let negative_zero = |v: &Value| v.as_f64().is_some_and(|f| f == 0.0 && f.is_sign_negative());
            if *kind == Int && obj.get(*name).is_some_and(negative_zero) {
                obj.insert((*name).into(), Value::from(0));
            }
        }
    }
    let mut out = raw.clone();
    zero(&mut out, &MODEL);
    if let Some(Value::Object(thinking)) = out.get_mut("thinking") {
        zero(thinking, &THINKING);
    }
    out
}

/// A catalog model as Go's typed decode reads it into `registry.ModelInfo` and
/// `json.Marshal` writes it back (model_registry.go): members match fields exactly, else
/// case-insensitively; null leaves a field at its zero value (and is `""` inside string
/// lists and header maps); integer fields take integer literals only; unknown members
/// are skipped; `json:"-"` fields are left out of the result. `Err` is the decode error
/// that makes Go refuse the whole catalog. `raw` itself is left as it is.
pub fn go_model_json(raw: &Map<String, Value>) -> Result<Value, String> {
    use crate::gostr::GoStr;
    fn field(fields: &[(&'static str, Kind, bool)], key: &str) -> Option<usize> {
        fields
            .iter()
            .position(|f| f.0 == key)
            .or_else(|| fields.iter().position(|f| f.0.go_eq_fold(key)))
    }
    fn err(key: &str, v: &Value) -> String {
        format!("cannot unmarshal {v} into field {key}")
    }
    fn string(key: &str, v: &Value) -> Result<String, String> {
        match v {
            Value::Null => Ok(String::new()),
            Value::String(s) => Ok(s.clone()),
            _ => Err(err(key, v)),
        }
    }
    /// Decodes `obj` into `out` (Go's struct, held as the fields set so far).
    fn decode(
        fields: &[(&'static str, Kind, bool)],
        obj: &Map<String, Value>,
        out: &mut [Option<Value>],
    ) -> Result<(), String> {
        for (key, v) in obj {
            let Some(i) = field(fields, key) else { continue };
            let (name, kind, _) = fields[i];
            if v.is_null() {
                // Null clears a pointer, slice or map; other fields keep their value.
                if matches!(kind, List | Thinking | Config | Native) {
                    out[i] = None;
                }
                continue;
            }
            out[i] = Some(match kind {
                Text => Value::String(string(name, v)?),
                Int => match v {
                    Value::Number(n) if n.is_i64() => Value::from(n.as_i64().unwrap_or_default()),
                    // `-0`, an integer literal, which serde reads as a float. A refresh
                    // refuses `-0.0` and other fractions by their text before this runs
                    // (`check_catalog_members`).
                    Value::Number(n) if n.as_f64().is_some_and(|f| f == 0.0 && f.is_sign_negative()) => Value::from(0),
                    _ => return Err(err(name, v)),
                },
                Flag => match v {
                    Value::Bool(b) => Value::Bool(*b),
                    _ => return Err(err(name, v)),
                },
                List => match v {
                    Value::Array(items) => Value::Array(
                        items
                            .iter()
                            .map(|item| string(name, item).map(Value::String))
                            .collect::<Result<_, _>>()?,
                    ),
                    _ => return Err(err(name, v)),
                },
                Thinking => {
                    let Value::Object(t) = v else { return Err(err(name, v)) };
                    // Decoding into a set pointer updates the struct it points to.
                    let mut inner = match out[i].take() {
                        Some(Value::Array(prev)) => prev.into_iter().map(|v| (!v.is_null()).then_some(v)).collect(),
                        _ => vec![None; THINKING.len()],
                    };
                    decode(&THINKING, t, &mut inner)?;
                    Value::Array(inner.into_iter().map(|v| v.unwrap_or(Value::Null)).collect())
                }
                Config => {
                    let Value::Object(c) = v else { return Err(err(name, v)) };
                    // The header map; nil and empty both marshal as absent (`omitempty`).
                    let mut headers = match out[i].take() {
                        Some(Value::Object(prev)) => prev,
                        _ => Map::new(),
                    };
                    for (k, h) in c {
                        if !k.as_str().go_eq_fold("override_header") {
                            continue;
                        }
                        match h {
                            Value::Null => headers.clear(),
                            // A map decode adds to the map already there.
                            Value::Object(m) => {
                                for (hk, hv) in m {
                                    headers.insert(hk.clone(), Value::String(string("override_header", hv)?));
                                }
                            }
                            _ => return Err(err("override_header", h)),
                        }
                    }
                    Value::Object(headers)
                }
                Native => {
                    let Value::Object(n) = v else { return Err(err(name, v)) };
                    for (k, b) in n {
                        let known = ["web_search", "tool_search"].iter().any(|f| *f == k || f.go_eq_fold(k));
                        if known && !matches!(b, Value::Null | Value::Bool(_)) {
                            return Err(err(k, b));
                        }
                    }
                    Value::Null
                }
            });
        }
        Ok(())
    }
    fn encode(fields: &[(&'static str, Kind, bool)], vals: Vec<Option<Value>>) -> Map<String, Value> {
        let mut out = Map::new();
        for ((name, kind, omit), v) in fields.iter().zip(vals) {
            let v = match (kind, v) {
                (Native, _) => continue,
                (_, None) if matches!(kind, List | Thinking | Config) => continue,
                (Text, None) => Value::from(""),
                (Int, None) => Value::from(0),
                (Flag, None) => Value::from(false),
                (Thinking, Some(Value::Array(t))) => {
                    let t = t.into_iter().map(|v| (!v.is_null()).then_some(v)).collect();
                    out.insert((*name).into(), Value::Object(encode(&THINKING, t)));
                    continue;
                }
                (Config, Some(Value::Object(h))) => {
                    let mut config = Map::new();
                    if !h.is_empty() {
                        // A Go map: keys sorted.
                        let sorted: std::collections::BTreeMap<String, Value> = h.into_iter().collect();
                        config.insert("override_header".into(), Value::Object(sorted.into_iter().collect()));
                    }
                    out.insert((*name).into(), Value::Object(config));
                    continue;
                }
                (_, Some(v)) => v,
                (_, None) => continue,
            };
            let empty = match &v {
                Value::String(s) => s.is_empty(),
                Value::Number(n) => n.as_i64() == Some(0),
                Value::Bool(b) => !b,
                Value::Array(a) => a.is_empty(),
                _ => false,
            };
            if !(*omit && empty) {
                out.insert((*name).into(), v);
            }
        }
        out
    }
    let mut vals = vec![None; MODEL.len()];
    decode(&MODEL, raw, &mut vals)?;
    // `support_configuration_update` is `json:"-"`.
    vals.truncate(MODEL.len() - 1);
    Ok(Value::Object(encode(&MODEL[..MODEL.len() - 1], vals)))
}
