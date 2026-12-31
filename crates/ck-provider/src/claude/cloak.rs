//! Claude Code cloaking (claude_executor_cloaking.go): billing and identity system
//! blocks, caller prompt relocation, current-date reminder, context management,
//! cache-control placement and TTL policy, and the fake/derived user identity.

use ck_config::gostr::GoStr;
use sha2::{Digest, Sha256};

use super::signals;
use crate::rawjson::{self, js_string};
pub(crate) mod compaction;

mod system;
pub(crate) use system::{SystemPlan, install_system, invalid_system_block, relocate_system_for_count};
mod cache_control;
pub(crate) use cache_control::{
    apply_ttls, billing_reminder, count_cache_controls, ensure_cache_control, finish_cache, place_cache,
};
mod words;
pub(crate) use words::SensitiveWords;

pub(crate) const CLI_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
pub(crate) const BILLING_PREFIX: &str = "x-anthropic-billing-header:";
const FINGERPRINT_SALT: &str = "59cf53e54c78";
pub(crate) const CONTEXT_MANAGEMENT: &str = r#"{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]}"#;
pub(crate) const FABLE_REPORTING: &str = "# Reporting outcomes\n\nReport what actually happened, not what you intended. When you say something is done, sent, saved, fixed, or verified, that claim must rest on a result you observed in this session — tool output, the file as it now reads, the page as it now loads — not on what the step should have produced. If you did not check, say you did not check. If any step failed, was skipped, or came back different from what you expected, say so in the first sentence of your report, before anything else, even when the rest of the work succeeded. Never quietly work around a failure in a way that makes it look resolved; a problem the user can see is recoverable, one your summary hides is not. When you stop before the task is complete, your first line says so plainly and names what is left. Do not describe partial work as done, and do not let a summary read as more certain than the evidence behind it.";

/// Official model IDs that reject a mid-conversation `role: system` turn.
const LEGACY_SYSTEM_REMINDER_MODELS: &[&str] = &[
    "claude-3-5-haiku-20241022",
    "claude-3-5-haiku-latest",
    "claude-3-7-sonnet-20250219",
    "claude-3-7-sonnet-latest",
    "claude-haiku-4-5",
    "claude-haiku-4-5-20251001",
    "claude-opus-4",
    "claude-opus-4-20250514",
    "claude-opus-4-1",
    "claude-opus-4-1-20250805",
    "claude-opus-4-5",
    "claude-opus-4-5-20251101",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-sonnet-4",
    "claude-sonnet-4-20250514",
    "claude-sonnet-4-5",
    "claude-sonnet-4-5-20250929",
    "claude-sonnet-4-6",
];

/// Lowercased model without any `provider/` prefix.
pub(crate) fn canonical_model(model: &str) -> String {
    let m = model.trim().go_lower();
    m.rsplit('/').next().unwrap_or_default().to_owned()
}

pub(crate) fn legacy_system_reminder(body: &str) -> bool {
    LEGACY_SYSTEM_REMINDER_MODELS.contains(&canonical_model(rawjson::get(body, "model").str()).as_str())
}

pub(crate) fn is_fable51(model: &str) -> bool {
    let m = model.trim().go_lower();
    ["fable-5-1", "fable-5.1", "mythos-5-1", "mythos-5.1"].iter().any(|t| {
        m.match_indices(t).take(1).any(|(i, _)| {
            let next = i + t.len();
            next >= m.len() || !m.as_bytes()[next].is_ascii_digit()
        })
    })
}
pub(crate) fn is_opus55(model: &str) -> bool {
    let m = canonical_model(model);
    m == "claude-opus-5-5" || m.starts_with("claude-opus-5-5[")
}

/// `{"type":"text","text":...}` with JSON.stringify escaping and an optional marker.
pub(crate) fn text_block(text: &str, cache: Option<&str>) -> String {
    match cache {
        Some(ttl) if !ttl.is_empty() => {
            format!(
                r#"{{"type":"text","text":{},"cache_control":{{"type":"ephemeral","ttl":{}}}}}"#,
                js_string(text),
                js_string(ttl)
            )
        }
        Some(_) => format!(
            r#"{{"type":"text","text":{},"cache_control":{{"type":"ephemeral"}}}}"#,
            js_string(text)
        ),
        None => format!(r#"{{"type":"text","text":{}}}"#, js_string(text)),
    }
}
const EPHEMERAL: Option<&str> = Some("");

/// The 3-character build hash Claude Code embeds in `cc_version`, sampling UTF-16
/// code units 4, 7 and 20 of the first user text.
fn fingerprint(message: &str, version: &str) -> String {
    let units: Vec<u16> = message.encode_utf16().collect();
    let sampled: Vec<u16> = [4, 7, 20]
        .iter()
        .map(|&i| units.get(i).copied().unwrap_or(u16::from(b'0')))
        .collect();
    let sampled = String::from_utf16_lossy(&sampled);
    let digest = Sha256::digest(format!("{FINGERPRINT_SALT}{sampled}{version}").as_bytes());
    super::session::hex(&digest)[..3].to_owned()
}

pub(crate) struct Billing<'a> {
    pub signed: bool,
    pub version: &'a str,
    pub message: &'a str,
    pub entrypoint: &'a str,
    pub workload: &'a str,
    pub subagent: bool,
    pub prev_req: &'a str,
    pub prompt_id: &'a str,
    pub human_turn: bool,
}

/// `generateBillingHeader`.
pub(crate) fn billing_header(b: &Billing<'_>) -> String {
    let entrypoint = if b.entrypoint.is_empty() { "cli" } else { b.entrypoint };
    let mut s = format!(
        "{BILLING_PREFIX} cc_version={}.{}; cc_entrypoint={entrypoint};",
        b.version,
        fingerprint(b.message, b.version)
    );
    if b.signed {
        s.push_str(" cch=00000;");
    }
    if !b.workload.is_empty() {
        s.push_str(&format!(" cc_workload={};", b.workload));
    }
    if b.subagent {
        s.push_str(" cc_is_subagent=true;");
    }
    if b.signed {
        if !b.prev_req.is_empty() {
            s.push_str(&format!(" cc_prev_req={};", b.prev_req));
        }
        if !b.prompt_id.is_empty() {
            s.push_str(&format!(" cc_prompt_id={};", b.prompt_id));
        }
        if b.human_turn {
            s.push_str(" cc_turn_origin=human;");
        }
    }
    s
}

pub(crate) fn first_user_index(body: &str) -> Option<usize> {
    rawjson::get(body, "messages")
        .items()
        .iter()
        .position(|m| m.get("role").str() == "user")
}

const DATE_REMINDER_PREFIX: &str = "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# currentDate\nToday's date is ";

/// Fingerprints and cache placement skip even incomplete date-prefixed blocks.
fn context_reminder(text: &str) -> bool {
    text.starts_with(DATE_REMINDER_PREFIX)
        || (text.starts_with("<system-reminder>") && text.contains("</system-reminder>"))
}

fn first_user_content(body: &str) -> rawjson::Value<'_> {
    first_user_index(body)
        .map(|idx| rawjson::get(body, &format!("messages.{idx}.content")))
        .unwrap_or_default()
}

pub(crate) fn fingerprint_message(body: &str) -> String {
    fingerprint_text(&first_user_content(body))
}

fn fingerprint_text(content: &rawjson::Value) -> String {
    if content.kind() == gjson::Kind::String {
        return content.str().to_owned();
    }
    content
        .items()
        .iter()
        .filter(|p| p.get("type").str() == "text")
        .map(|p| p.get("text").str().to_owned())
        .find(|t| !context_reminder(t))
        .unwrap_or_default()
}

/// `isValidClaudeCacheControl` (v8.0.27, be8c35f): only an object whose `type` is the
/// string `ephemeral` is a breakpoint; `null` and other shapes are ignored.
pub(crate) fn valid_cache_control(cc: &rawjson::Value) -> bool {
    cc.kind() == gjson::Kind::Object
        && cc.get("type").kind() == gjson::Kind::String
        && cc.get("type").str() == "ephemeral"
}

/// `isExplicitPromptCacheMode` (v8.0.27, eb6a768): any of the request's forms sets
/// `prompt_cache_options.mode` to `explicit` (case-insensitive).
///
/// Per request: a substring scan of each form, and a key lookup only in a form that
/// may hold the key. The lookup is Go's gjson: with duplicate `prompt_cache_options`
/// members it reads the first one that has a `mode`.
pub(crate) fn explicit_cache_mode(bodies: &[&str]) -> bool {
    bodies.iter().any(|body| {
        signals::may_contain(body, &["prompt_cache_options"])
            && crate::json::get(body.as_bytes(), "prompt_cache_options.mode")
                .str()
                .trim()
                .eq_ignore_ascii_case("explicit")
    })
}

/// `stripPromptCacheOptions`: the option is CPA's, never Anthropic's.
pub(crate) fn strip_prompt_cache_options(body: String) -> String {
    rawjson::delete_owned(body, "prompt_cache_options")
}

pub(crate) fn thinking_accepts_clear(body: &str) -> bool {
    matches!(rawjson::get(body, "thinking.type").str(), "enabled" | "adaptive")
}

/// `injectClaudeCodeContextManagement`.
pub(crate) fn inject_context_management(body: &str) -> Option<String> {
    (!rawjson::get(body, "context_management").exists() && compaction::accepts_context(body))
        .then(|| rawjson::set_raw(body, "context_management", CONTEXT_MANAGEMENT))
}

/// `reconcileClaudeCodeContextManagement`.
pub(crate) fn reconcile_context_management(body: String, eligible: bool, caller_owned: bool, injected: bool) -> String {
    let current = rawjson::get(&body, "context_management");
    if !thinking_accepts_clear(&body) {
        if caller_owned || !injected || current.json() != CONTEXT_MANAGEMENT {
            return body;
        }
        return rawjson::delete(&body, "context_management");
    }
    if !eligible || caller_owned || current.exists() || !compaction::accepts_context(&body) {
        return body;
    }
    rawjson::set_raw(&body, "context_management", CONTEXT_MANAGEMENT)
}

/// `generateFakeUserIDWithSessionID` for non-CLI-profile cloaking.
pub(crate) fn fake_user_id(session_id: &str) -> String {
    let session = uuid::Uuid::parse_str(session_id)
        .map(|_| session_id.to_owned())
        .unwrap_or_else(|_| super::session::new_v4());
    let mut bytes = [0u8; 32];
    let _ = getrandom::fill(&mut bytes);
    format!(
        r#"{{"device_id":"{}","account_uuid":"","session_id":{}}}"#,
        super::session::hex(&bytes),
        rawjson::go_string(&session)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn billing() -> Billing<'static> {
        Billing {
            signed: true,
            version: "2.1.280",
            message: "Local question",
            entrypoint: "cli",
            workload: "",
            subagent: false,
            prev_req: "",
            prompt_id: "83ec619f-ab81-4d70-9c67-44c3865291b9",
            human_turn: true,
        }
    }

    #[test]
    fn current_date_keeps_question_bytes_and_block_members() {
        let date = system::date_reminder("2026-04-01");
        let question = "\r\n Explain \"X\" & <Y>\t ";
        let scoped = r#"{"type":"ephemeral","scope":"local"}"#;
        let timed = r#"{"type":"ephemeral","scope":"local","ttl":"5m"}"#;
        let block = |text: &str, marker: &str| {
            format!(
                r#"{{"type":"text","text":{},"cache_control":{marker},"extra":42}}"#,
                js_string(text)
            )
        };
        for explicit in [false, true] {
            let plan = SystemPlan {
                strict: false,
                billing: billing(),
                date: "2026-04-02",
                explicit,
            };
            for (input, marker) in [
                (block(&format!("{}{question}", date.trim_end()), scoped), scoped),
                (format!("{},{}", block(&date, timed), block(question, timed)), timed),
            ] {
                let body = format!(r#"{{"messages":[{{"role":"user","content":[{input}]}}]}}"#);
                let out = install_system(body, &plan);
                let content = rawjson::get(&out, "messages.0.content");
                assert_eq!(content.items().len(), 2);
                assert_eq!(content.get("0.text").str(), system::date_reminder(plan.date));
                assert_eq!(content.get("1").json(), block(question, marker));
            }
        }
    }

    #[test]
    fn current_date_skips_adjacent_reminder_for_billing_and_cache() {
        let plan = SystemPlan {
            strict: false,
            billing: billing(),
            date: "2026-04-02",
            explicit: false,
        };
        let date = system::date_reminder("2026-04-01");
        let reminder = "<system-reminder>\nCaller instructions\n</system-reminder>";
        let body = serde_json::json!({"messages":[{"role":"user","content":[
            {"type":"text","text":format!("{date}{reminder}")},
            {"type":"text","text":"Explain X"}
        ]}]});
        let out = install_system(body.to_string(), &plan);
        let content = rawjson::get(&out, "messages.0.content");
        assert_eq!(content.get("1.text").str(), format!("\n\n{reminder}"));
        assert!(!content.get("1.cache_control").exists());
        assert_eq!(content.get("2.text").str(), "Explain X");
        assert_eq!(content.get("2.cache_control.type").str(), "ephemeral");
        let header = rawjson::get(&out, "system.0.text");
        assert!(header.str().contains("cc_version=2.1.280.910;"), "{}", header.str());
    }

    #[test]
    fn billing_header_matches_go_capture() {
        assert_eq!(
            billing_header(&billing()),
            "x-anthropic-billing-header: cc_version=2.1.280.b43; cc_entrypoint=cli; cch=00000; cc_prompt_id=83ec619f-ab81-4d70-9c67-44c3865291b9; cc_turn_origin=human;"
        );
    }
}
