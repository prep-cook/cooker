//! Reasoning levels of an entry: what a client version and the providers allow.

use super::*;

/// `intersectThinkingSupport`.
pub(super) fn intersect_thinking(a: &ThinkingSupport, b: &ThinkingSupport) -> ThinkingSupport {
    let mut max = a.max;
    if b.max > 0 && (max == 0 || b.max < max) {
        max = b.max;
    }
    ThinkingSupport {
        min: a.min.max(b.min),
        max,
        zero_allowed: a.zero_allowed && b.zero_allowed,
        dynamic_allowed: a.dynamic_allowed && b.dynamic_allowed,
        // Go leaves DisableType out of the intersection.
        disable_type: String::new(),
        levels: intersect(&a.levels, &b.levels),
    }
}

/// `intersectStringSlices`: `a`'s items also in `b` (case-insensitive), deduplicated.
pub(super) fn intersect(a: &[String], b: &[String]) -> Vec<String> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let key = |s: &String| s.trim().go_lower();
    let b: HashSet<String> = b.iter().map(key).collect();
    let mut seen = HashSet::new();
    a.iter()
        .filter(|item| {
            let k = key(item);
            b.contains(&k) && seen.insert(k)
        })
        .cloned()
        .collect()
}

fn reasoning_description(level: &str) -> &str {
    match level {
        "none" => "No reasoning",
        "minimal" => "Fastest responses with minimal reasoning",
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balances speed and reasoning depth for everyday tasks",
        "high" => "Greater reasoning depth for complex problems",
        "xhigh" => "Extra high reasoning depth for complex problems",
        "max" => "Maximum available reasoning depth for complex problems",
        other => other,
    }
}

/// `applyCodexClientThinkingMetadata`: the levels the client may pick, medium by
/// default when offered.
pub(super) fn apply_thinking(entry: &mut Map, thinking: &ThinkingSupport, version: &str) {
    let mut levels = Vec::new();
    let (mut default, mut first) = (String::new(), String::new());
    for raw in &thinking.levels {
        let level = normalize_level(raw, version);
        if level.is_empty() {
            continue;
        }
        if first.is_empty() {
            first.clone_from(&level);
        }
        if (default.is_empty() && level != "none") || level == "medium" {
            default.clone_from(&level);
        }
        let mut item = Map::new();
        item.insert(
            "description".into(),
            GoValue::String(reasoning_description(&level).to_owned()),
        );
        item.insert("effort".into(), GoValue::String(level));
        levels.push(GoValue::Object(item));
    }
    if levels.is_empty() {
        entry.insert("supported_reasoning_levels".into(), GoValue::Array(levels));
        entry.remove("default_reasoning_level");
        return;
    }
    if default.is_empty() {
        default = first;
    }
    entry.insert("supported_reasoning_levels".into(), GoValue::Array(levels));
    entry.insert("default_reasoning_level".into(), GoValue::String(default));
}

/// `sanitizeCodexClientReasoningMetadata`: only levels this client version knows.
pub(super) fn sanitize_reasoning(entry: &mut Map, version: &str) {
    let Some(GoValue::Array(raw)) = entry.get("supported_reasoning_levels") else {
        return;
    };
    let mut levels = Vec::new();
    let mut allowed = HashSet::new();
    for item in raw {
        let GoValue::Object(item) = item else {
            continue;
        };
        let level = normalize_level(&string(item, "effort"), version);
        if level.is_empty() {
            continue;
        }
        let mut item = item.clone();
        item.insert("effort".into(), GoValue::String(level.clone()));
        levels.push(item);
        allowed.insert(level);
    }
    if levels.is_empty() {
        entry.insert("supported_reasoning_levels".into(), GoValue::Array(Vec::new()));
        entry.remove("default_reasoning_level");
        return;
    }
    let mut default = normalize_level(&string(entry, "default_reasoning_level"), version);
    if !allowed.contains(&default) {
        default = string(&levels[0], "effort");
    }
    entry.insert(
        "supported_reasoning_levels".into(),
        GoValue::Array(levels.into_iter().map(GoValue::Object).collect()),
    );
    entry.insert("default_reasoning_level".into(), GoValue::String(default));
}

fn normalize_level(raw: &str, version: &str) -> String {
    let level = raw.trim().go_lower();
    let allowed: &[&str] = if extended_levels(version) {
        &LEVELS
    } else {
        &LEGACY_LEVELS
    };
    if allowed.contains(&level.as_str()) {
        level
    } else {
        String::new()
    }
}

/// `supportsExtendedReasoningLevels`: `max` and `ultra` need Codex 0.144.0; an empty or
/// unparseable version keeps them.
pub(super) fn extended_levels(version: &str) -> bool {
    let version = version.trim();
    version.is_empty() || compare_versions(version, "0.144.0").is_none_or(|c| c >= 0)
}

/// `parseDottedVersion`: `v` prefix and `-`/`+` suffixes dropped; `None` when a part is
/// not a non-negative integer.
fn parse_version(version: &str) -> Vec<i64> {
    let mut version = version.trim();
    if let Some(rest) = version.strip_prefix(['v', 'V']) {
        version = rest;
    }
    if let Some(cut) = version.find(['-', '+']) {
        version = &version[..cut];
    }
    let mut parts = Vec::new();
    for part in version.split('.').map(str::trim).filter(|p| !p.is_empty()) {
        match part.parse::<i64>() {
            Ok(n) if n >= 0 => parts.push(n),
            _ => return Vec::new(),
        }
    }
    parts
}

pub(super) fn compare_versions(a: &str, b: &str) -> Option<i32> {
    let (a, b) = (parse_version(a), parse_version(b));
    if a.is_empty() || b.is_empty() {
        return None;
    }
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return Some(if x < y { -1 } else { 1 });
        }
    }
    Some(0)
}
