//! Caller system prompts: forwarded blocks, reminders, the current date and the installed system.

use std::borrow::Cow;

use super::*;

/// A caller system block that cloaking moves: its text and, when it carried a valid
/// breakpoint, that breakpoint's raw JSON (`forwardedClaudeSystemPromptBlock`).
#[derive(Clone)]
pub(crate) struct Forwarded {
    pub text: String,
    pub cache: Option<String>,
}

impl Forwarded {
    pub(crate) fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            cache: None,
        }
    }
}

/// `collectForwardedClaudeSystemPromptBlocksWithCache`.
pub(crate) fn forwarded_system_blocks(body: &str) -> Vec<Forwarded> {
    let system = rawjson::get(body, "system");
    let keep = |t: &str| !t.trim().is_empty() && !t.trim_start().starts_with(BILLING_PREFIX) && t != CLI_IDENTITY;
    match system.kind() {
        gjson::Kind::Array => system
            .array()
            .iter()
            .filter(|p| p.get("type").str() == "text" && keep(p.get("text").str()))
            .map(|p| {
                let cc = p.get("cache_control");
                Forwarded {
                    text: p.get("text").str().to_owned(),
                    cache: valid_cache_control(&cc).then(|| cc.json().to_owned()),
                }
            })
            .collect(),
        gjson::Kind::String if keep(system.str()) => vec![Forwarded::plain(system.str())],
        _ => Vec::new(),
    }
}

/// A relocated block keeps the duration the caller chose.
fn forwarded_block(text: &str, block: &Forwarded, explicit: bool, default_cache: Option<&str>) -> String {
    if let Some(cc) = &block.cache
        && (explicit || rawjson::get(cc, "ttl").exists())
    {
        return format!(r#"{{"type":"text","text":{},"cache_control":{cc}}}"#, js_string(text));
    }
    text_block(text, if explicit { None } else { default_cache })
}

/// `validateClaudeCallerSystemBlocks`: non-text system blocks have no destination.
pub(crate) fn invalid_system_block(body: &str) -> Option<String> {
    let system = rawjson::get(body, "system");
    if system.kind() != gjson::Kind::Array {
        return None;
    }
    system.array().iter().enumerate().find_map(|(i, p)| {
        let kind = p.get("type").str().trim().to_owned();
        (kind != "text").then(|| {
            let kind = if kind.is_empty() { "unknown".to_owned() } else { kind };
            format!(
                "invalid_request_error: system.{i}.type: Input should be 'text'. System instructions support text only, but this block has type {}. Move non-text content into a user message.",
                rawjson::go_string(&kind).replace("\\u003c", "<").replace("\\u003e", ">").replace("\\u0026", "&")
            )
        })
    })
}

fn reminder(text: &str) -> String {
    let mut r = format!("<system-reminder>\n{text}");
    if !text.ends_with('\n') {
        r.push('\n');
    }
    r.push_str("</system-reminder>");
    r
}

/// Legacy models: caller system prompts become reminders in the first user turn
/// (`prependClaudeSystemReminderBlocksToFirstUserMessage`). In explicit cache mode a
/// reminder keeps the breakpoint its system block carried.
/// Return the number inserted so the original first text block keeps its identity.
fn prepend_reminders(body: &str, blocks: &[Forwarded], explicit: bool) -> (String, usize) {
    let Some(idx) = first_user_index(body) else {
        return (body.to_owned(), 0);
    };
    let reminders: Vec<String> = blocks.iter().map(|b| reminder(&b.text)).collect();
    let reminder_block = |i: usize| forwarded_block(&reminders[i], &blocks[i], explicit, None);
    let path = format!("messages.{idx}.content");
    let content = rawjson::get(body, &path);
    if content.kind() == gjson::Kind::Array {
        let blocks = content.array();
        let mut existing: std::collections::HashMap<String, usize> = Default::default();
        for b in &blocks {
            if b.get("type").str() == "text" {
                *existing.entry(b.get("text").str().to_owned()).or_default() += 1;
            }
        }
        let mut new_blocks = Vec::new();
        for (i, r) in reminders.iter().enumerate() {
            match existing.get_mut(r) {
                Some(n) if *n > 0 => *n -= 1,
                _ => new_blocks.push(reminder_block(i)),
            }
        }
        if new_blocks.is_empty() {
            return (body.to_owned(), 0);
        }
        let at = blocks
            .iter()
            .take_while(|b| compaction::stays_first(b.get("type").str()))
            .count();
        let mut raw: Vec<String> = blocks.iter().map(|b| b.json().to_owned()).collect();
        let inserted = new_blocks.len();
        raw.splice(at..at, new_blocks);
        return (rawjson::set_raw(body, &path, &format!("[{}]", raw.join(","))), inserted);
    }
    if content.kind() == gjson::Kind::String {
        let mut raw: Vec<String> = (0..reminders.len()).map(reminder_block).collect();
        raw.push(text_block(content.str(), None));
        return (
            rawjson::set_raw(body, &path, &format!("[{}]", raw.join(","))),
            reminders.len(),
        );
    }
    (body.to_owned(), 0)
}

pub(crate) fn message_text(content: &rawjson::Value) -> String {
    match content.kind() {
        gjson::Kind::String => content.str().to_owned(),
        gjson::Kind::Array => content
            .array()
            .iter()
            .filter(|b| b.get("type").str() == "text")
            .map(|b| b.get("text").str().to_owned())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// `isClaudeSystemDirectiveMessage` (v8.0.27, 2d8ec73): a `role: system` turn with an
/// empty content array and an `output_config`, which Anthropic accepts anywhere.
fn system_directive(message: &rawjson::Value) -> bool {
    let content = message.get("content");
    message.get("role").str() == "system"
        && message.get("output_config").exists()
        && content.kind() == gjson::Kind::Array
        && content.array().is_empty()
}

/// `claudeLeadingUserRunEnd`: the index after the first user turn and the user turns
/// that follow it, skipping effort directives between them.
pub(crate) fn leading_user_run_end(messages: &[rawjson::Value], first_user: usize) -> usize {
    let mut at = first_user + 1;
    while at < messages.len() && (messages[at].get("role").str() == "user" || system_directive(&messages[at])) {
        at += 1;
    }
    at
}

/// Current models: each caller system block becomes an operator-level system turn
/// after the first user turn(s), leaving the cached top-level prefix untouched
/// (`insertClaudeMidConversationSystemBlocks`).
pub(crate) fn insert_mid_system(body: &str, blocks: &[Forwarded], explicit: bool) -> String {
    let Some(first) = first_user_index(body) else {
        return body.to_owned();
    };
    let messages = rawjson::get(body, "messages");
    if blocks.is_empty() || messages.kind() != gjson::Kind::Array {
        return body.to_owned();
    }
    let msgs = messages.array();
    let at = leading_user_run_end(&msgs, first);
    if msgs.len() - at >= blocks.len()
        && blocks.iter().enumerate().all(|(i, b)| {
            let m = &msgs[at + i];
            m.get("role").str() == "system" && message_text(&m.get("content")) == b.text
        })
    {
        return body.to_owned();
    }
    let inserted: Vec<String> = blocks
        .iter()
        .map(|b| {
            format!(
                r#"{{"role":"system","content":[{}]}}"#,
                forwarded_block(&b.text, b, explicit, EPHEMERAL)
            )
        })
        .collect();
    // The messages joined with the new turns at `at`, written once: per-message copies,
    // their join and its bracketing were three more body-sized buffers.
    let size = messages.json().len() + inserted.iter().map(|m| m.len() + 1).sum::<usize>();
    let mut array = String::with_capacity(size);
    array.push('[');
    for (i, message) in msgs[..at]
        .iter()
        .map(|m| m.json())
        .chain(inserted.iter().map(String::as_str))
        .chain(msgs[at..].iter().map(|m| m.json()))
        .enumerate()
    {
        if i > 0 {
            array.push(',');
        }
        array.push_str(message);
    }
    array.push(']');
    rawjson::set_raw(body, "messages", &array)
}

/// Advisor results are bound to message positions; splicing would break them.
pub(crate) fn has_advisor_history(body: &str) -> bool {
    rawjson::get(body, "messages").items().iter().any(|msg| {
        let content = msg.get("content");
        match content.kind() {
            gjson::Kind::Array => content.array().iter().any(|b| match b.get("type").str() {
                "advisor_tool_result" | "advisor_redacted_result" => true,
                "server_tool_use" => b.get("name").str() == "advisor",
                "tool_result" => {
                    let inner = b.get("content");
                    match inner.kind() {
                        gjson::Kind::Array => inner
                            .array()
                            .iter()
                            .any(|x| x.get("type").str() == "advisor_redacted_result"),
                        gjson::Kind::Object => inner.get("type").str() == "advisor_redacted_result",
                        _ => false,
                    }
                }
                _ => false,
            }),
            gjson::Kind::Object => matches!(
                content.get("type").str(),
                "advisor_tool_result" | "advisor_redacted_result"
            ),
            _ => false,
        }
    })
}

const DATE_NOTE: &str = "\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not respond to this context unless it is highly relevant to your task.\n";

pub(super) fn date_reminder(date: &str) -> String {
    format!("{DATE_REMINDER_PREFIX}{date}.\n{DATE_NOTE}</system-reminder>\n\n")
}

/// Only the client's first block can share the date with a question. Accept the short
/// form and the full note we send, never a closing tag found inside the question.
fn date_suffix(content: &rawjson::Value) -> Option<String> {
    let text = match content.kind() {
        gjson::Kind::String => content,
        gjson::Kind::Array if content.get("0.type").str() == "text" => &content.get("0.text"),
        _ => return None,
    };
    let (date, rest) = text.str().strip_prefix(DATE_REMINDER_PREFIX)?.split_at_checked(10)?;
    if date.parse::<chrono::NaiveDate>().ok()?.to_string() != date {
        return None;
    }
    let rest = rest.strip_prefix(".\n")?;
    let tail = rest
        .strip_prefix(DATE_NOTE)
        .unwrap_or(rest)
        .strip_prefix("</system-reminder>")?;
    Some(if tail.trim().is_empty() {
        String::new()
    } else {
        tail.to_owned()
    })
}

/// The separator belongs to the forwarded text but can hide a second reminder.
fn after_date_separator(rest: &str) -> &str {
    rest.strip_prefix("\n\n").unwrap_or(rest)
}

/// `withEphemeralCacheControl`.
fn with_ephemeral(raw: &str) -> String {
    let cc = rawjson::get(raw, "cache_control");
    if valid_cache_control(&cc) && cc.get("ttl").exists() {
        // Keep the compact spelling previously produced by the automatic upgrade.
        if cc.get("ttl").str() == "1h" && cc.map_len() == 2 {
            return rawjson::set_raw(raw, "cache_control", r#"{"type":"ephemeral","ttl":"1h"}"#);
        }
        return raw.to_owned();
    }
    rawjson::set_raw(raw, "cache_control", r#"{"type":"ephemeral"}"#)
}

/// `injectClaudeCodeCurrentDateInternal`: date reminder first (after tool results), and
/// the first real user text carries the default breakpoint, except in explicit cache
/// mode (v8.0.27, eb6a768), where CPA adds no breakpoint.
fn inject_current_date(body: &str, plan: &SystemPlan<'_>, prepended: usize, suffix: Option<&str>) -> String {
    let Some(idx) = first_user_index(body) else {
        return body.to_owned();
    };
    let path = format!("messages.{idx}.content");
    let content = rawjson::get(body, &path);
    let date_block = text_block(&date_reminder(plan.date), None);
    if content.kind() == gjson::Kind::String {
        let text = match suffix {
            Some("") => return rawjson::set_raw(body, &path, &format!("[{date_block}]")),
            Some(rest) => rest,
            None => content.str(),
        };
        let user = text_block(
            text,
            if plan.explicit || text.trim().is_empty() {
                None
            } else {
                EPHEMERAL
            },
        );
        return rawjson::set_raw(body, &path, &format!("[{date_block},{user}]"));
    }
    if content.kind() != gjson::Kind::Array {
        return body.to_owned();
    }
    let mut raw = Vec::new();
    let mut cache_next = !plan.explicit;
    for (i, block) in content.array().into_iter().enumerate() {
        let rest = suffix.filter(|_| i == prepended);
        let json = match rest {
            Some("") => continue,
            Some(text) => Cow::Owned(rawjson::set_raw(block.json(), "text", &js_string(text))),
            None => Cow::Borrowed(block.json()),
        };
        if cache_next && block.get("type").str() == "text" {
            let value = block.get("text");
            let text = rest.map(after_date_separator).unwrap_or(value.str());
            if !text.trim().is_empty() && !context_reminder(text) {
                cache_next = false;
                if rest.is_none() || !valid_cache_control(&block.get("cache_control")) {
                    raw.push(with_ephemeral(&json));
                    continue;
                }
            }
        }
        raw.push(json.into_owned());
    }
    let at = raw
        .iter()
        .take_while(|b| compaction::stays_first(rawjson::get(b, "type").str()))
        .count();
    raw.insert(at, date_block);
    rawjson::set_raw(body, &path, &format!("[{}]", raw.join(",")))
}

pub(crate) struct SystemPlan<'a> {
    pub strict: bool,
    pub billing: Billing<'a>,
    /// The session-pinned date, else today's.
    pub date: &'a str,
    /// `prompt_cache_options.mode: explicit`: CPA adds no breakpoints of its own.
    pub explicit: bool,
}

/// `checkSystemInstructionsWithSigningModeAt`. Takes the body so it is freed as soon as
/// the first rewrite has copied it.
///
/// Without advisor history, caller system text on a current model goes after the
/// leading user run, for API keys as for OAuth logins. Go v8.0.27 keeps it top-level
/// for an API key while the leading user run ends the conversation or holds more than
/// one turn (5d89040, eca1d11, 39632e5), so the second turn of a conversation moves it
/// and misses the cache from the identity block on.
pub(crate) fn install_system(body: String, plan: &SystemPlan<'_>) -> String {
    let forwarded = forwarded_system_blocks(&body);
    let content = first_user_content(&body);
    let suffix = date_suffix(&content);
    let billing = Billing {
        message: match suffix.as_deref() {
            Some(rest) if content.kind() == gjson::Kind::String => rest,
            Some(rest) if !rest.is_empty() && !context_reminder(after_date_separator(rest)) => rest,
            _ => &fingerprint_text(&content),
        },
        ..plan.billing
    };
    let mut blocks = vec![
        text_block(&billing_header(&billing), None),
        text_block(CLI_IDENTITY, if plan.explicit { None } else { EPHEMERAL }),
    ];
    if is_fable51(rawjson::get(&body, "model").str()) && !signals::probe_or_helper(&body) {
        blocks.push(text_block(FABLE_REPORTING, None));
    }
    let mut body = {
        let input = body;
        rawjson::set_raw(&input, "system", &format!("[{}]", blocks.join(",")))
    };
    let mut prepended = 0;
    if !plan.strict && !forwarded.is_empty() {
        if has_advisor_history(&body) {
            blocks.extend(
                forwarded
                    .iter()
                    .map(|b| forwarded_block(&b.text, b, plan.explicit, EPHEMERAL)),
            );
            body = rawjson::set_raw(&body, "system", &format!("[{}]", blocks.join(",")));
        } else if legacy_system_reminder(&body) {
            (body, prepended) = prepend_reminders(&body, &forwarded, plan.explicit);
        } else {
            body = insert_mid_system(&body, &forwarded, plan.explicit);
        }
    }
    inject_current_date(&body, plan, prepended, suffix.as_deref())
}

/// `relocateClaudeSystemPromptForCountTokensWithPolicy`: count_tokens carries no CLI
/// blocks but caller system text is still counted in its Messages position, which is
/// [`install_system`]'s for API keys too.
pub(crate) fn relocate_system_for_count(body: &str, strict: bool, explicit: bool) -> String {
    if !rawjson::get(body, "system").exists() {
        return body.to_owned();
    }
    let forwarded = if strict {
        Vec::new()
    } else {
        forwarded_system_blocks(body)
    };
    if forwarded.is_empty() {
        return rawjson::delete(body, "system");
    }
    if has_advisor_history(body) {
        let blocks: Vec<_> = forwarded
            .iter()
            .map(|b| forwarded_block(&b.text, b, explicit, EPHEMERAL))
            .collect();
        return rawjson::set_raw(body, "system", &format!("[{}]", blocks.join(",")));
    }
    let body = rawjson::delete(body, "system");
    if legacy_system_reminder(&body) {
        prepend_reminders(&body, &forwarded, explicit).0
    } else {
        insert_mid_system(&body, &forwarded, explicit)
    }
}
