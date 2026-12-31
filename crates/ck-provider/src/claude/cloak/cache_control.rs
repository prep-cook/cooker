//! Cache-control markers: placement, the block limit and the TTL policy.

use super::*;

fn blank_text(block: &rawjson::Value) -> bool {
    block.get("type").str() == "text" && block.get("text").str().trim().is_empty()
}

fn discarded(path: &str, block: &str) -> bool {
    (path.starts_with("system.") || path.starts_with("messages.")) && blank_text(&rawjson::parse(block))
}

pub(crate) fn count_cache_controls(body: &str) -> usize {
    if !signals::may_contain(body, &["cache_control"]) {
        return 0;
    }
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

const MARKER: &str = r#"{"type":"ephemeral"}"#;

/// Only marked blocks and the two possible insertion sites need to survive the walk.
struct Marker<'a> {
    block: rawjson::Value<'a>,
    replacement: Option<String>,
    blank: bool,
    global: Option<bool>,
}

impl Marker<'_> {
    fn remove(&mut self, key: &str) {
        let raw = self.replacement.as_deref().unwrap_or_else(|| self.block.json());
        let edited = if self.block.kind() == gjson::Kind::String {
            rawjson::delete(raw, &format!("0.{key}"))
        } else {
            rawjson::delete(raw, key)
        };
        self.replacement = Some(edited);
    }
}

fn collect<'a>(blocks: &[rawjson::Value<'a>], marked: &mut Vec<Marker<'a>>, tools: bool) {
    for block in blocks {
        let cc = block.get("cache_control");
        if valid_cache_control(&cc) {
            marked.push(Marker {
                block: block.clone(),
                replacement: None,
                blank: !tools && blank_text(block),
                global: Some(cc.get("scope").str() == "global"),
            });
        }
    }
}

/// Search backwards so a request without markers only needs its last eligible turn.
fn message_target<'a>(
    messages: &[&'a str],
    scan: bool,
    root: bool,
    marked: &mut Vec<Marker<'a>>,
) -> Option<rawjson::Value<'a>> {
    let last = rawjson::parse(messages.last()?);
    let mut target = None;
    let mut found = false;
    for &message in messages.iter().rev() {
        if found && !signals::may_contain(message, &["cache_control"]) {
            continue;
        }
        let content = rawjson::get(message, "content");
        let blocks = content.items();
        let before = marked.len();
        if scan {
            collect(&blocks, marked, false);
            marked[before..].reverse();
        }
        if found || !matches!(rawjson::get(message, "role").str(), "user" | "assistant") {
            continue;
        }
        let eligible = if content.kind() == gjson::Kind::String && !content.str().trim().is_empty() {
            content
        } else if let Some(block) = blocks.iter().rev().find(|b| !blank_text(b)) {
            if matches!(
                block.get("type").str(),
                "" | "thinking" | "redacted_thinking" | "compaction"
            ) {
                continue;
            }
            block.clone()
        } else {
            continue;
        };
        found = true;
        if is_final_system(&last) {
            target = Some(last.get("content"));
        } else if root || marked[before..].iter().all(|m| m.blank) {
            target = Some(eligible);
        }
        if !scan {
            break;
        }
    }
    marked.reverse();
    target
}

/// A more specific block marker wins over the root, which is consumed only once.
fn mark<'a>(markers: &mut Vec<Marker<'a>>, block: rawjson::Value<'a>, root: Option<&str>) {
    let marker = root.unwrap_or(MARKER);
    let pos = block.json().as_ptr();
    let i = markers.partition_point(|m| m.block.json().as_ptr() < pos);
    if markers.get(i).is_some_and(|m| m.block.json().as_ptr() == pos) {
        if block.get("cache_control").map_len() != 1 || rawjson::parse(marker).map_len() <= 1 {
            return;
        }
        markers.remove(i);
    }
    let replacement = if block.kind() == gjson::Kind::String {
        wrapped(&block, marker)
    } else {
        rawjson::set_raw(block.json(), "cache_control", marker)
    };
    markers.insert(
        i,
        Marker {
            block,
            replacement: Some(replacement),
            blank: false,
            global: Some(rawjson::get(marker, "scope").str() == "global"),
        },
    );
}

fn wrapped(block: &rawjson::Value, marker: &str) -> String {
    format!(
        r#"[{{"type":"text","text":{},"cache_control":{marker}}}]"#,
        js_string(block.str())
    )
}

pub(crate) fn place_cache(body: String, explicit: bool, cloaked: bool) -> (String, bool) {
    rewrite(body, explicit, cloaked, true)
}

pub(crate) fn finish_cache(body: String) -> String {
    place_cache(body, true, false).0
}

pub(crate) fn ensure_cache_control(body: String) -> String {
    rewrite(body, false, true, false).0
}

fn rewrite(body: String, explicit: bool, cloaked: bool, finish: bool) -> (String, bool) {
    let scan = signals::may_contain(&body, &["cache_control"]);
    if explicit && !scan {
        return (body, false);
    }
    let [tools, system, messages, original, thread] = signals::cache_fields(&body);
    let messages: Vec<_> = signals::message_slices(messages.json()).collect();
    let mut edits = Vec::new();
    let mut root = valid_cache_control(&original).then(|| original.json());
    let has_root = root.is_some();
    let (mut tool_marks, mut system_marks, mut message_marks) = (vec![], vec![], vec![]);
    let tools = tools.items();
    let blocks = system.items();
    if scan {
        collect(&tools, &mut tool_marks, true);
        collect(&blocks, &mut system_marks, false);
    }
    let target = message_target(&messages, scan, has_root, &mut message_marks);
    let unmarked = !has_root && tool_marks.is_empty() && system_marks.iter().chain(&message_marks).all(|m| m.blank);
    let owns = !explicit && (cloaked || unmarked);
    if owns {
        if let Some(block) = target {
            mark(&mut message_marks, block, root.take());
        }
        if system.kind() == gjson::Kind::String && !system.str().trim().is_empty() {
            mark(&mut system_marks, system, root.take());
        } else if let Some(block) = blocks
            .iter()
            .rev()
            .find(|b| matches!(b.get("type").str(), "" | "text") && !b.get("text").str().trim().is_empty())
        {
            if root.is_some() || system_marks.iter().all(|m| m.blank) {
                mark(&mut system_marks, block.clone(), root.take());
            }
        } else if (root.is_some() || tool_marks.iter().all(|m| blank_text(&m.block)))
            && let Some(tool) = tools.iter().rev().find(|t| !t.get("defer_loading").bool())
        {
            mark(&mut tool_marks, tool.clone(), root.take());
        }
    }
    if has_root && root.is_none() {
        edits.push((root_member(&body, &original), String::new()));
    }
    let mut sections = [tool_marks, system_marks, message_marks];
    if finish {
        // A non-null thread and an unmoved root each reserve one slot.
        let slots = 4 - usize::from(thread.kind() != gjson::Kind::Null) - usize::from(root.is_some());
        limit(&mut sections, slots);
        if narrow(&mut sections)
            && let Some(cc) = root
            && rawjson::get(cc, "scope").str() == "global"
        {
            edits.push((cc, rawjson::delete(cc, "scope")));
        }
    }
    for marker in sections.iter_mut().flatten() {
        if let Some(replacement) = marker.replacement.take() {
            edits.push((marker.block.json(), replacement));
        }
    }
    (rebuild(&body, edits).unwrap_or(body), owns)
}

/// Drop non-final system and tool markers first, then messages.
fn limit(sections: &mut [Vec<Marker>; 3], max: usize) {
    let count = sections.iter().flatten().filter(|m| !m.blank).count();
    if count <= max && !sections.iter().flatten().any(|m| m.blank) {
        return;
    }
    let [tools, system, messages] = sections;
    let last = |items: &[Marker]| items.iter().rposition(|m| !m.blank).unwrap_or_default();
    let (s, t) = (last(system), last(tools));
    let (s, last_s) = system.split_at_mut(s);
    let (t, last_t) = tools.split_at_mut(t);
    let mut excess = count.saturating_sub(max);
    for m in s.iter_mut().chain(t).chain(messages).chain(last_s).chain(last_t) {
        if m.blank || excess != 0 {
            m.remove("cache_control");
            m.global = None;
            if !m.blank {
                excess -= 1;
            }
        }
    }
}

/// Scope can only narrow in evaluation order, after evictions.
fn narrow(sections: &mut [Vec<Marker>; 3]) -> bool {
    let mut narrower = false;
    for marker in sections.iter_mut().flatten() {
        match marker.global {
            Some(false) => narrower = true,
            Some(true) if narrower => marker.remove("cache_control.scope"),
            _ => {}
        }
    }
    narrower
}

/// Match member deletion without shifting any block offsets. Even escaped, the
/// key cannot contain a literal comma or brace. Only the first key takes the next comma.
fn root_member<'a>(body: &'a str, root: &rawjson::Value) -> &'a str {
    let start = rawjson::offset(body, root).unwrap();
    let mut end = start + root.json().len();
    let mut from = body[..start].rfind([',', '{']).unwrap();
    if body.as_bytes()[from] == b'{' {
        from += 1;
        if let Some(tail) = body[end..].trim_start().strip_prefix(',') {
            end = body.len() - tail.len();
        }
    }
    &body[from..end]
}

fn rebuild(body: &str, mut edits: Vec<(&str, String)>) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_unstable_by_key(|(raw, _)| raw.as_ptr());
    let capacity = edits
        .iter()
        .fold(body.len(), |len, (raw, new)| len - raw.len() + new.len());
    let mut out = String::with_capacity(capacity);
    let mut at = 0;
    for (raw, replacement) in edits {
        let start = raw.as_ptr() as usize - body.as_ptr() as usize;
        out.push_str(&body[at..start]);
        out.push_str(&replacement);
        at = start + raw.len();
    }
    out.push_str(&body[at..]);
    Some(out)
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

    #[test]
    fn only_a_non_null_thread_reserves_a_slot() {
        let block = text_block("x", EPHEMERAL);
        let blocks = vec![block; 4].join(",");
        for thread in ["", r#""thread":null,"#] {
            let body = format!(r#"{{{thread}"system":[{blocks}]}}"#);
            let ptr = body.as_ptr();
            let out = finish_cache(body);
            assert_eq!(out.as_ptr(), ptr);
            assert_eq!(count_cache_controls(&out), 4);
        }
        let body = format!(r#"{{"system":[{blocks}],"t\u0068read":{{}}}}"#);
        assert_eq!(
            finish_cache(body.clone()),
            rawjson::delete(&body, "system.0.cache_control")
        );
    }

    fn generated(rng: &mut fastrand::Rng, n: usize) -> String {
        let mut slots = [false; 8];
        slots[..n].fill(true);
        rng.shuffle(&mut slots);
        let mut marker = |i: usize| {
            let key = if rng.bool() {
                "cache_control"
            } else {
                r"cache\u005fcontrol"
            };
            if !slots[i] {
                return if rng.bool() {
                    format!(r#", "{key}" : null"#)
                } else {
                    String::new()
                };
            }
            let ttl = ["", r#", "ttl": "5m""#, r#", "ttl":"1h""#, r#", "ttl":null"#][rng.usize(..4)];
            let scope = if rng.bool() { r#", "scope" : "global""# } else { "" };
            format!(r#", "{key}" : {{ "type" : "ephemeral"{ttl}{scope} }}"#)
        };
        let [a, b, c, d, e, f, g, root] = std::array::from_fn(&mut marker);
        let tools = if !slots[0] && !slots[1] && rng.bool() {
            "[]".to_owned()
        } else {
            format!(
                r#"[{{"name":"a"{a}}},{{"name":"b", "defer_loading":{}{b} }}]"#,
                rng.bool()
            )
        };
        let system = if !slots[2] && !slots[3] && rng.bool() {
            ["[]", r#""s\/s""#, r#"" ""#][rng.usize(..3)].to_owned()
        } else {
            format!(r#"[{{"type":"text", "text":"s"{c} }}, {{"text":"t"{d}}}]"#)
        };
        let kind = ["text", "tool_result", "thinking", "redacted_thinking", "compaction"][rng.usize(..5)];
        let content = if !slots[5] && !slots[6] && rng.bool() {
            ["[]", r#""hi\n\u0021""#, r#"" ""#][rng.usize(..3)].to_owned()
        } else {
            format!(r#"[{{"type":"{kind}","text":"x"{f} }}, {{"type":"text", "text":" "{g}}}]"#)
        };
        let tail = if rng.bool() {
            r#", {"role":"system","content":"end"}"#
        } else {
            ""
        };
        let thread = if rng.bool() { r#""thread":"t", "# } else { "" };
        format!(
            r#" {{ {thread}"messages":[{{"role":"user","content":[{{"type":"text","text":"y"{e}}}]}},
            {{"role":"assistant", "content" : {content} }}{tail}]{root}, "system" : {system}, "tools":{tools} }} "#
        )
    }

    #[test]
    fn unmarked_request_without_a_target_keeps_its_buffer() {
        for explicit in [false, true] {
            let input = r#"{"system":" ","messages":[{"role":"user","content":[] }]}"#.to_owned();
            let ptr = input.as_ptr();
            let (out, owns) = place_cache(input, explicit, false);
            assert_eq!(ptr, out.as_ptr());
            assert_eq!(owns, !explicit);
        }
    }

    // Pin the full byte stream, including whitespace, escapes and member order.
    #[test]
    fn generated_marker_bytes() {
        let mut rng = fastrand::Rng::with_seed(1227);
        let mut digest = Sha256::new();
        let mut inputs = vec![
            r#"{}"#.to_owned(),
            r#"{"messages":[],"tools":[],"system":[]}"#.to_owned(),
            r#"{"system":"hi","messages":[{"role":"user","content":"ok"}]}"#.to_owned(),
            r#"{"tools":[{}, {"name":"x"}],"messages":[{"role":"user","content":[{"type":"text","text":"a"}]}]}"#
                .to_owned(),
            r#"{"cache\u005fcontrol":{"type":"ephemeral"},"messages":[{"role":"user","content":"hi"}]}"#.to_owned(),
        ];
        inputs.extend((0..280).map(|i| generated(&mut rng, i % 7)));
        for input in inputs {
            let count = count_cache_controls(&input);
            digest.update(count.to_le_bytes());
            digest.update(ensure_cache_control(input.clone()));
            for (explicit, confirmed, cloaked) in [
                (false, false, false),
                (false, false, true),
                (true, false, false),
                (false, true, false),
            ] {
                let (body, owns) = if confirmed {
                    (input.clone(), false)
                } else {
                    place_cache(input.clone(), explicit, cloaked)
                };
                digest.update([u8::from(owns)]);
                digest.update(&body);
                for hour in [false, true] {
                    digest.update(apply_ttls(body.clone(), &input, owns && hour));
                }
            }
        }
        assert_eq!(
            format!("{:x}", digest.finalize()),
            "048698fd4eac82e6dfaec2af8270e113ee3c852fee818a7b431603640b2d0933"
        );
    }
}
