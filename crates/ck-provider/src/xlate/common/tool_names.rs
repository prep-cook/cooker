//! Tool and function name mapping.

use super::*;

// ---------------------------------------------------------------------------------------
// Function names and file data (util/util.go, common/file_data.go)

/// util.SanitizeFunctionName: runes outside `[a-zA-Z0-9_.:-]` (each invalid byte counts
/// as one) become `_`, a leading non-letter gets a `_` prefix, at most 64 bytes.
pub fn sanitize_function_name(name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return vec![];
    }
    let mut s: Vec<u8> = go_runes(name)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                c as u8
            } else {
                b'_'
            }
        })
        .collect();
    if !(s[0].is_ascii_alphabetic() || s[0] == b'_') {
        s.truncate(63);
        s.insert(0, b'_');
    }
    s.truncate(64);
    s
}

/// util.SanitizedToolNameMap: sanitized name -> declared name for request tools (top-level
/// `name`) whose names need sanitizing; the first declaration wins.
pub fn sanitized_tool_name_map(raw: &[u8]) -> Option<HashMap<Vec<u8>, Vec<u8>>> {
    if raw.is_empty() || !gj::valid(raw) {
        return None;
    }
    let tools = gj::get(raw, "tools");
    if !tools.is_array() {
        return None;
    }
    let mut out = HashMap::new();
    tools.each(|_, tool| {
        let name = trim_space(&tool.get("name").bytes()).to_vec();
        if !name.is_empty() {
            let sanitized = sanitize_function_name(&name);
            if sanitized != name {
                out.entry(sanitized).or_insert(name);
            }
        }
        true
    });
    (!out.is_empty()).then_some(out)
}

/// util.RestoreSanitizedToolName.
pub fn restore_sanitized_tool_name(map: Option<&HashMap<Vec<u8>, Vec<u8>>>, name: &[u8]) -> Vec<u8> {
    map.and_then(|m| m.get(name))
        .filter(|_| !name.is_empty())
        .cloned()
        .unwrap_or_else(|| name.to_vec())
}
