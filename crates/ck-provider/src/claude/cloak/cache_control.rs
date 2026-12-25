//! Cache-control markers: placement, the block limit and the TTL policy.

use super::*;

fn blank_text(block: &rawjson::Value) -> bool {
    block.get("type").str() == "text" && block.get("text").str().trim().is_empty()
}

fn discarded(path: &str, block: &str) -> bool {
    (path.starts_with("system.") || path.starts_with("messages.")) && blank_text(&rawjson::parse(block))
}

pub(crate) fn count_cache_controls(body: &str) -> usize {
    signals::blocks(body)
        .iter()
        .filter(|(path, block)| valid_cache_control(&rawjson::get(block, "cache_control")) && !discarded(path, block))
        .count()
}

fn control_path(path: &str) -> String {
    if path.is_empty() {
        "cache_control".into()
    } else {
        format!("{path}.cache_control")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ttl {
    Hour,
    FiveMinutes,
    Default,
}

fn duration(cc: &rawjson::Value) -> Ttl {
    let ttl = cc.get("ttl");
    if !ttl.exists() {
        Ttl::Default
    } else if ttl.str() == "1h" {
        Ttl::Hour
    } else {
        Ttl::FiveMinutes
    }
}

/// Read the caller's order before relocation, automatic placement or eviction.
fn caller_policy(body: &str, default_hour: bool) -> TtlPolicy {
    let mut implicit_short = false;
    let mut explicit_short = false;
    let mut hour = false;
    if signals::may_contain(body, &["5m", "1h"]) {
        for (_, block) in signals::blocks(body) {
            let cc = rawjson::get(&block, "cache_control");
            if !valid_cache_control(&cc) {
                continue;
            }
            match duration(&cc) {
                Ttl::Hour if implicit_short || explicit_short => return TtlPolicy::Invalid { implicit_short },
                Ttl::Hour => hour = true,
                Ttl::FiveMinutes => explicit_short = true,
                Ttl::Default => implicit_short = true,
            }
        }
    }
    TtlPolicy::Ordered {
        default_hour: default_hour && (!explicit_short || hour),
    }
}

enum TtlPolicy {
    Invalid { implicit_short: bool },
    Ordered { default_hour: bool },
}

/// Only the final marker order matters: earlier edits can move or replace blocks.
/// An explicit five-minute write always ends the hour prefix, including one set by a rule.
pub(crate) fn apply_ttls(mut body: String, caller: &str, default_hour: bool) -> String {
    if !default_hour && !signals::may_contain(&body, &["1h"]) {
        return body;
    }
    let policy = caller_policy(caller, default_hour);
    let markers: Vec<_> = signals::blocks(&body)
        .into_iter()
        .filter_map(|(path, block)| {
            let cc = rawjson::get(&block, "cache_control");
            valid_cache_control(&cc).then(|| (control_path(&path), duration(&cc)))
        })
        .collect();
    let mut split = 0;
    for (i, (_, ttl)) in markers.iter().enumerate() {
        match ttl {
            Ttl::FiveMinutes => break,
            Ttl::Hour => split = i + 1,
            Ttl::Default => match policy {
                TtlPolicy::Ordered { default_hour: true } => split = i + 1,
                // Keep the first-short cutoff for input already inverted on arrival.
                TtlPolicy::Invalid { implicit_short: true } => break,
                _ => {}
            },
        }
    }
    for (i, (path, ttl)) in markers.into_iter().enumerate() {
        if i < split && ttl == Ttl::Default {
            body = set_hour(&body, &path);
        } else if i >= split && ttl == Ttl::Hour {
            body = rawjson::delete_owned(body, &format!("{path}.ttl"));
        }
    }
    body
}

// Keep the CLI's compact spelling and field order for automatic upgrades.
fn set_hour(body: &str, path: &str) -> String {
    let cc = rawjson::get(body, path);
    let scope = cc.get("scope");
    if cc.map_len() != 1 + usize::from(scope.exists()) {
        return rawjson::set_str(body, &format!("{path}.ttl"), "1h");
    }
    let mut upgraded = String::from(r#"{"type":"ephemeral","ttl":"1h""#);
    if scope.exists() {
        upgraded.push_str(&format!(r#","scope":{}"#, scope.json()));
    }
    upgraded.push('}');
    rawjson::set_raw(body, path, &upgraded)
}

/// Enforce the limit before narrowing scope.
pub(crate) fn finish_cache(body: String) -> String {
    let body = enforce_cache_limit(body, 4);
    let mut paths = Vec::new();
    let mut narrower = false;
    for (path, block) in signals::blocks(&body) {
        let parsed = rawjson::get(&block, "cache_control");
        if !valid_cache_control(&parsed) {
            continue;
        }
        if parsed.get("scope").str() != "global" {
            narrower = true;
        } else if narrower {
            paths.push(format!("{}.scope", control_path(&path)));
        }
    }
    paths.iter().fold(body, |body, path| rawjson::delete(&body, path))
}

/// `enforceCacheControlLimit`: drop the earliest non-final system/tool markers, then
/// message markers, then any remaining system/tool markers.
///
/// One walk finds every marker; the chosen blocks are rewritten on their own and
/// spliced into one copy of the body (removing a `cache_control` key never moves
/// another block, so their offsets and paths stay valid).
fn enforce_cache_limit(body: String, mut max: usize) -> String {
    if !rawjson::valid(&body) {
        return body;
    }
    let blocks = signals::blocks(&body);
    let (blank, marked): (Vec<_>, Vec<_>) = blocks
        .iter()
        .filter(|(_, block)| valid_cache_control(&rawjson::get(block, "cache_control")))
        .partition(|(path, block)| discarded(path, block));
    let total = marked.len();
    // Anthropic reserves one breakpoint for thread continuation (v8.0.27, 26e5efb). The
    // lookup matters only once the markers reach the limit.
    if total >= max && super::super::thread::present(&body) {
        max = max.saturating_sub(1);
    }
    if total <= max && blank.is_empty() {
        drop(blocks);
        return body;
    }
    let in_section = |section: &str| -> Vec<_> {
        marked
            .iter()
            .copied()
            .filter(|(path, _)| path.split('.').next() == Some(section))
            .collect()
    };
    let (system, tools, messages) = (in_section("system"), in_section("tools"), in_section("messages"));
    // Go's phases in order: each one is reached only once every earlier candidate went.
    let last = |marked: &[_]| marked.len().saturating_sub(1);
    let (s, t) = (last(&system), last(&tools));
    // The root is evaluated last and keeps its slot ahead of the other markers.
    let order = [&system[..s], &tools[..t], &messages[..], &system[s..], &tools[t..]].concat();
    let mut edits = Vec::new();
    let mut by_path = Vec::new();
    for (path, block) in blank
        .into_iter()
        .chain(order.into_iter().take(total.saturating_sub(max)))
    {
        match block {
            std::borrow::Cow::Borrowed(raw) => {
                let start = raw.as_ptr() as usize - body.as_ptr() as usize;
                edits.push((start, start + raw.len(), rawjson::delete(raw, "cache_control")));
            }
            std::borrow::Cow::Owned(_) => by_path.push(format!("{path}.cache_control")),
        }
    }
    edits.sort_by_key(|(start, ..)| *start);
    let mut out = String::with_capacity(body.len());
    let mut at = 0;
    for (start, end, block) in &edits {
        out.push_str(&body[at..*start]);
        out.push_str(block);
        at = *end;
    }
    out.push_str(&body[at..]);
    drop(blocks);
    by_path.iter().fold(out, |body, path| rawjson::delete(&body, path))
}

/// Automatic placement uses the caller's root marker once, on the last eligible
/// content. A more specific block marker wins over the root.
pub(crate) fn ensure_cache_control(mut body: String) -> String {
    let root = rawjson::get(&body, "cache_control");
    let mut marker = valid_cache_control(&root).then(|| root.json().to_owned());
    if let Some(path) = message_target(&body, marker.is_some()) {
        body = mark(body, &path, marker.take().as_deref());
    }
    let system = rawjson::get(&body, "system");
    if system.kind() == gjson::Kind::String && !system.str().trim().is_empty() {
        return mark(body, "system", marker.as_deref());
    }
    let blocks = system.items();
    if let Some(i) = blocks
        .iter()
        .rposition(|b| matches!(b.get("type").str(), "" | "text") && !b.get("text").str().trim().is_empty())
    {
        if marker.is_none() && marked(&blocks) {
            return body;
        }
        return mark(body, &format!("system.{i}"), marker.as_deref());
    }
    let tools = rawjson::get(&body, "tools").items();
    if marker.is_none() && marked(&tools) {
        return body;
    }
    if let Some(i) = tools.iter().rposition(|t| !t.get("defer_loading").bool()) {
        return mark(body, &format!("tools.{i}"), marker.as_deref());
    }
    body
}

const MARKER: &str = r#"{"type":"ephemeral"}"#;

fn marked(blocks: &[rawjson::Value]) -> bool {
    blocks
        .iter()
        .any(|b| valid_cache_control(&b.get("cache_control")) && !blank_text(b))
}

fn mark(mut body: String, path: &str, root: Option<&str>) -> String {
    let target = rawjson::get(&body, path);
    let marker = root.unwrap_or(MARKER);
    if target.kind() == gjson::Kind::String {
        let block = format!(
            r#"[{{"type":"text","text":{},"cache_control":{marker}}}]"#,
            js_string(target.str())
        );
        body = rawjson::set_raw(&body, path, &block);
    } else {
        let existing = target.get("cache_control");
        if !valid_cache_control(&existing) || (existing.map_len() == 1 && rawjson::parse(marker).map_len() > 1) {
            body = rawjson::set_raw(&body, &control_path(path), marker);
        }
    }
    if root.is_some() {
        rawjson::delete_owned(body, "cache_control")
    } else {
        body
    }
}

fn is_final_system(last: &rawjson::Value) -> bool {
    last.get("role").str() == "system"
        && last.get("content").kind() == gjson::Kind::String
        && !last.get("content").str().trim().is_empty()
}

/// Fallback billing includes a reminder string but skips reminders in arrays.
/// Match the original rolling cache: even blank strings were eligible, and only
/// block markers (including those on blanks) disabled automatic placement.
pub(crate) fn billing_reminder(body: &str) -> Option<String> {
    if !signals::may_contain(body, &["<system-reminder>"]) {
        return None;
    }
    let messages = rawjson::get(body, "messages").items();
    let first = messages.iter().position(|m| m.get("role").str() == "user")?;
    let text = messages[first].get("content");
    if text.kind() != gjson::Kind::String || !(context_reminder(text.str()) || date_reminder_prefix(text.str())) {
        return None;
    }
    let later_target = messages[first + 1..].iter().any(|message| {
        let role = message.get("role");
        if !matches!(role.str(), "user" | "assistant") {
            return false;
        }
        let content = message.get("content");
        content.kind() == gjson::Kind::String
            || content.items().last().is_some_and(|last| {
                !matches!(
                    (role.str(), last.get("type").str()),
                    ("assistant", "thinking" | "redacted_thinking") | (_, "compaction")
                )
            })
    });
    let wrapped = !later_target
        && !is_final_system(messages.last()?)
        && !signals::blocks(body)
            .iter()
            .any(|(path, block)| !path.is_empty() && valid_cache_control(&rawjson::get(block, "cache_control")));
    Some(if wrapped { String::new() } else { text.str().to_owned() })
}

fn message_target(body: &str, root: bool) -> Option<String> {
    let messages = rawjson::get(body, "messages").items();
    let final_system = is_final_system(messages.last()?);
    for (i, message) in messages.iter().enumerate().rev() {
        if !matches!(message.get("role").str(), "user" | "assistant") {
            continue;
        }
        let content = message.get("content");
        let blocks = content.items();
        let target = if content.kind() == gjson::Kind::String && !content.str().trim().is_empty() {
            format!("messages.{i}.content")
        } else if let Some(j) = blocks.iter().rposition(|block| !blank_text(block)) {
            if matches!(
                blocks[j].get("type").str(),
                "" | "thinking" | "redacted_thinking" | "compaction"
            ) {
                continue;
            }
            format!("messages.{i}.content.{j}")
        } else {
            continue;
        };
        if final_system {
            return Some(format!("messages.{}.content", messages.len() - 1));
        }
        return (root || !marked(&blocks)).then_some(target);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_control_walk_reads_each_block_in_go_order() {
        // The system default is five minutes. Only the message hour conflicts with it.
        let body = r#"{"messages":[{"role":"user","content":"cache_control"},{"role":"user","content":[{"type":"text","text":"\"cache_control\":{}"},{"type":"text","text":"b","cache_control":{"type":"ephemeral","ttl":"1h"}}]}],"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],"tools":[{"name":"t","cache_control":{"type":"ephemeral","ttl":"1h"}}]}"#;
        assert_eq!(count_cache_controls(body), 3);
        assert!(signals::has_1h_ttl(body));
        let placed = finish_cache(body.to_owned());
        assert_eq!(
            apply_ttls(placed, body, false),
            rawjson::delete(body, "messages.1.content.1.cache_control.ttl")
        );
        // If the intervening system default came from the proxy instead, both hours stay.
        let caller = rawjson::delete(body, "system.0.cache_control");
        let placed = finish_cache(body.to_owned());
        let upgraded = apply_ttls(placed, &caller, false);
        assert!(
            upgraded
                .contains(r#""system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"}}]"#)
        );
        assert_eq!(upgraded.matches(r#""ttl":"1h""#).count(), 3);
        let paths: Vec<String> = signals::blocks(body).into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            paths,
            ["tools.0", "system.0", "messages.1.content.0", "messages.1.content.1"]
        );
    }
}
