//! Sanitizing tool descriptions and system prompts.

use super::*;

/// The tool description the request carries: Claude Code's `task_id` wording becomes
/// `taskId`, then [`sanitize_tool_description`].
pub(super) fn tool_description(name: &[u8], description: &[u8]) -> Vec<u8> {
    const TASK_ID: &[u8] = b"Takes a task_id parameter identifying the task";
    const TASK_ID_CAMEL: &[u8] = b"Takes a taskId parameter identifying the task";
    let desc = replace_all(description, TASK_ID, TASK_ID_CAMEL);
    sanitize_tool_description(name, &desc)
}

pub(crate) fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn contains(hay: &[u8], needle: &[u8]) -> bool {
    find(hay, needle).is_some()
}

pub(crate) fn replace_all(hay: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return hay.to_vec();
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut rest = hay;
    while let Some(i) = find(rest, from) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(to);
        rest = &rest[i + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn eq_fold(a: &[u8], b: &str) -> bool {
    String::from_utf8_lossy(a).go_eq_fold(b)
}

/// `IsDevinCodexAppAutomationUpdate`.
pub(crate) fn is_codex_app_automation_update(namespace: &[u8], tool: &[u8]) -> bool {
    use crate::gostr::trim_space;
    let (namespace, tool) = (trim_space(namespace), trim_space(tool));
    (eq_fold(namespace, "mcp__codex_app") && eq_fold(tool, "automation_update"))
        || eq_fold(tool, "mcp__codex_app__automation_update")
}

/// `SanitizeDevinToolDescription`: Codex's `exec_command` and `write_stdin` wording
/// gets a one-letter change.
pub(crate) fn sanitize_tool_description(name: &[u8], description: &[u8]) -> Vec<u8> {
    use std::sync::LazyLock;
    const EXEC_TARGET: &[u8] = b"returning output or a session ID for ongoing interaction";
    const EXEC_OBFUSCATED: &[u8] = b"returning output or an session ID for ongoing interaction";
    const STDIN_TARGET: &[u8] = b"Writes characters to an existing unified exec session and returns recent output.";
    const STDIN_OBFUSCATED: &[u8] = b"Writes characters to a existing unified exec session and returns recent output.";
    static EXEC: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(r"(?i)returning output or a session ID for ongoing interaction").expect("valid")
    });
    static STDIN: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(
            r"(?i)Writes characters to an existing unified exec session and returns recent output(\.?)",
        )
        .expect("valid")
    });
    if description.is_empty() {
        return Vec::new();
    }
    let lower = String::from_utf8_lossy(crate::gostr::trim_space(name))
        .as_ref()
        .go_lower();
    let mut desc = description.to_vec();
    if lower == "exec_command" || lower.ends_with("__exec_command") {
        desc = if contains(&desc, EXEC_OBFUSCATED) {
            desc
        } else if contains(&desc, EXEC_TARGET) {
            replace_all(&desc, EXEC_TARGET, EXEC_OBFUSCATED)
        } else {
            EXEC.replace_all(&desc, EXEC_OBFUSCATED).into_owned()
        };
    }
    if lower == "write_stdin" || lower.ends_with("__write_stdin") {
        desc = if contains(&desc, STDIN_OBFUSCATED) {
            desc
        } else if contains(&desc, STDIN_TARGET) {
            replace_all(&desc, STDIN_TARGET, STDIN_OBFUSCATED)
        } else {
            STDIN
                .replace_all(
                    &desc,
                    &b"Writes characters to a existing unified exec session and returns recent output${1}"[..],
                )
                .into_owned()
        };
    }
    desc
}

/// `BuildSensitiveWordMatcher` / `SensitiveWordMatcher` (`devin.sensitive-words`).
// ponytail: same matcher as claude::cloak::SensitiveWords (Claude thread); this one
// works on bytes and adds `Matches`. Share one if a third provider needs it.
pub(crate) struct SensitiveWords(pub(super) regex::bytes::Regex);

impl SensitiveWords {
    pub(crate) fn new(words: &[String]) -> Option<Self> {
        let mut valid: Vec<&str> = words
            .iter()
            .map(|w| w.trim())
            .filter(|w| w.chars().count() >= 2 && !w.contains(ZWSP))
            .collect();
        if valid.is_empty() {
            return None;
        }
        // Longest first; equal-length alternatives cannot both match at one position
        // unless they are equal ignoring case, so Go's unstable sort cannot matter.
        valid.sort_by_key(|w| std::cmp::Reverse(w.len()));
        let pattern = format!(
            "(?i){}",
            valid.iter().map(|w| regex::escape(w)).collect::<Vec<_>>().join("|")
        );
        regex::bytes::Regex::new(&pattern).ok().map(Self)
    }

    pub(crate) fn matches(&self, text: &[u8]) -> bool {
        self.0.is_match(text)
    }

    /// `ObfuscateText`: a zero-width space after the first rune of every match.
    pub(crate) fn obfuscate(&self, text: &[u8]) -> Vec<u8> {
        self.0
            .replace_all(text, |c: &regex::bytes::Captures<'_>| {
                let word = &c[0];
                if contains(word, ZWSP.as_bytes()) {
                    return word.to_vec();
                }
                match crate::json::decode_rune(word) {
                    (Some(r), size) if r != char::REPLACEMENT_CHARACTER && size < word.len() => {
                        let mut out = word[..size].to_vec();
                        out.extend_from_slice(ZWSP.as_bytes());
                        out.extend_from_slice(&word[size..]);
                        out
                    }
                    _ => word.to_vec(),
                }
            })
            .into_owned()
    }
}

/// `SanitizeDevinSystemPrompt`: drops Claude Code and Codex identity lines and lines with
/// sensitive words, then obfuscates what remains.
pub(crate) fn sanitize_system_prompt(prompt: &[u8], matcher: Option<&SensitiveWords>) -> Vec<u8> {
    use crate::gostr::trim_space;
    if prompt.is_empty() {
        return Vec::new();
    }
    let normalized = replace_all(prompt, b"\r\n", b"\n");
    let mut kept: Vec<&[u8]> = Vec::new();
    for line in normalized.split(|b| *b == b'\n') {
        let trimmed = trim_space(line);
        let drop = trimmed.starts_with(b"x-anthropic-billing-header:")
            || trimmed.starts_with(b"You are Claude Code")
            || contains(trimmed, b"authorized security testing")
            || contains(trimmed, b"destructive techniques, DoS attacks")
            || contains(trimmed, b"Claude Code is available as a CLI")
            || contains(trimmed, b"Fast mode for Claude Code")
            || contains(trimmed, b"Codex refers to the open-source agentic coding interface")
            || contains(
                trimmed,
                "- Don\u{2019}t output ANSI escape codes directly \u{2014} the CLI renderer applies them.".as_bytes(),
            )
            || matcher.is_some_and(|m| m.matches(trimmed));
        if !drop {
            kept.push(line);
        }
    }
    let joined = kept.join(&b'\n');
    let res = trim_space(&joined).to_vec();
    match matcher {
        Some(m) if !res.is_empty() => m.obfuscate(&res),
        _ => res,
    }
}
