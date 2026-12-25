//! Claude tool ids and tool input schemas.

use super::*;

// ---------------------------------------------------------------------------------------
// Tool IDs and names (common/request.go, util/claude_tool_id.go)

const TOOLU_LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// `toolu_` plus 24 random alphanumerics (common.GenerateClaudeToolCallID).
pub fn generate_claude_tool_call_id() -> Vec<u8> {
    let mut rng = rand::rng();
    let mut out = b"toolu_".to_vec();
    out.extend((0..24).map(|_| TOOLU_LETTERS[rng.random_range(0..TOOLU_LETTERS.len())]));
    out
}

/// Replaces every rune outside `[a-zA-Z0-9_-]` (each invalid byte counts as one) with `_`
/// (also Codex's sanitizeToolName).
pub fn sanitize(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let (c, n) = gj::decode_rune(&s[i..]);
        match c {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => out.push(c as u8),
            _ => out.push(b'_'),
        }
        i += n;
    }
    out
}

static TOOL_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn sanitize_claude_tool_id(id: &[u8]) -> Vec<u8> {
    let s = sanitize(id);
    if s.is_empty() {
        let n = TOOL_ID_COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        return format!("toolu_{}_{n}", now_nanos()).into_bytes();
    }
    s
}

pub fn sanitize_claude_function_name(name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return vec![];
    }
    let mut s = sanitize(name);
    s.truncate(64);
    if s.is_empty() {
        s.push(b'_');
    }
    s
}

// ---------------------------------------------------------------------------------------
// Claude tool schema (util/claude_schema.go)

const EMPTY_SCHEMA: &[u8] = br#"{"type":"object","properties":{}}"#;

/// `json.Unmarshal(raw, &map[string]json.RawMessage)`; `None` for errors and `null`.
fn raw_object(raw: &[u8]) -> Option<BTreeMap<String, Vec<u8>>> {
    if !gj::valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    if !root.is_object() {
        return None;
    }
    let mut map = BTreeMap::new();
    root.each(|k, v| {
        map.insert(gj::go_unquote(&k.raw).unwrap_or_default(), v.raw.to_vec());
        true
    });
    Some(map)
}

/// `json.Unmarshal(raw, &[]string)`.
fn raw_strings(raw: &[u8]) -> Option<Vec<String>> {
    if !gj::valid(raw) {
        return None;
    }
    let root = gj::parse(raw);
    match root.kind {
        Kind::Null => Some(vec![]),
        Kind::Json if root.is_array() => root
            .array()
            .iter()
            .map(|v| match v.kind {
                Kind::String => gj::go_unquote(&v.raw),
                Kind::Null => Some(String::new()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn marshal_raw_map(map: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut out = vec![b'{'];
    for (i, (k, v)) in map.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        gj::marshal_str(&mut out, k.as_bytes(), true);
        out.push(b':');
        out.extend(gj::compact(v, true));
    }
    out.push(b'}');
    out
}

/// util.NormalizeClaudeToolInputSchema: always an object schema, with union branch
/// properties (and allOf requirements) folded into the root. Go re-marshals through maps,
/// so keys come out sorted and values compacted and HTML-escaped.
pub fn normalize_claude_tool_input_schema(schema: Option<&[u8]>) -> Vec<u8> {
    let Some(mut root) = schema.filter(|s| !s.is_empty()).and_then(raw_object) else {
        return EMPTY_SCHEMA.to_vec();
    };
    let object = |raw: Option<&Vec<u8>>| raw.and_then(|r| raw_object(r)).unwrap_or_default();
    let mut properties = object(root.get("properties"));
    for union in ["anyOf", "oneOf", "allOf"] {
        let Some(raw) = root.remove(union) else {
            continue;
        };
        let branches = if gj::valid(&raw) && gj::parse(&raw).is_array() {
            gj::parse(&raw).array().iter().map(|b| b.raw.to_vec()).collect()
        } else if gj::valid(&raw) && gj::parse(&raw).kind == Kind::Null {
            vec![]
        } else {
            continue;
        };
        for branch in branches {
            let Some(branch) = raw_object(&branch) else {
                continue;
            };
            if !schema_can_be_object(&branch) {
                continue;
            }
            for (name, property) in object(branch.get("properties")) {
                properties.entry(name).or_insert(property);
            }
            if union == "allOf" {
                merge_required(&mut root, branch.get("required"));
            }
        }
    }
    root.insert("type".into(), br#""object""#.to_vec());
    root.insert("properties".into(), marshal_raw_map(&properties));
    marshal_raw_map(&root)
}

fn schema_can_be_object(schema: &BTreeMap<String, Vec<u8>>) -> bool {
    let Some(raw) = schema.get("type") else {
        return true;
    };
    if gj::valid(raw) {
        let value = gj::parse(raw);
        match value.kind {
            Kind::String => return &*value.s == b"object",
            Kind::Null => return false,
            _ => {}
        }
    }
    raw_strings(raw).is_some_and(|types| types.iter().any(|t| t == "object"))
}

fn merge_required(root: &mut BTreeMap<String, Vec<u8>>, branch: Option<&Vec<u8>>) {
    let mut required = root.get("required").and_then(|r| raw_strings(r)).unwrap_or_default();
    let Some(names) = branch.and_then(|b| raw_strings(b)) else {
        return;
    };
    for name in names {
        if !required.contains(&name) {
            required.push(name);
        }
    }
    if !required.is_empty() {
        root.insert("required".into(), gj::quote_all(&required));
    }
}

// ---------------------------------------------------------------------------------------
// Structured output (common/claude_system.go)

const JSON_OBJECT_INSTRUCTION: &str = "You must format your entire response as a valid JSON object. Do not include any explanations, markdown code blocks (such as ```json), or any text outside of the JSON object.";

pub fn claude_structured_output_instruction(format: &Res<'_>) -> Vec<u8> {
    if !format.exists() {
        return vec![];
    }
    match norm(&format.get("type")).as_str() {
        "json_object" => JSON_OBJECT_INSTRUCTION.into(),
        "json_schema" => {
            let json_schema = format.get("json_schema");
            let mut schema = json_schema.get("schema");
            if !schema.exists() {
                schema = format.get("schema");
            }
            if !schema.exists() {
                return JSON_OBJECT_INSTRUCTION.into();
            }
            let mut out = b"You must format your entire response as valid JSON that conforms strictly to the following JSON schema:\n".to_vec();
            for (key, label) in [("name", "Schema Name: "), ("description", "Schema Description: ")] {
                let mut value = trim_space(&json_schema.get(key).bytes()).to_vec();
                if value.is_empty() {
                    value = trim_space(&format.get(key).bytes()).to_vec();
                }
                if !value.is_empty() {
                    out.extend_from_slice(label.as_bytes());
                    out.extend_from_slice(&value);
                    out.push(b'\n');
                }
            }
            out.extend_from_slice(b"JSON Schema:\n");
            out.extend_from_slice(&schema.raw);
            out.extend_from_slice(b"\nDo not include any explanations, markdown code blocks (such as ```json), or any text outside of the JSON object.");
            out
        }
        _ => vec![],
    }
}
