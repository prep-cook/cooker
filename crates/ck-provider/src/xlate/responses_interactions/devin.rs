//! Devin tool description rewrites.

use super::*;

/// isDevinModel.
pub(super) fn is_devin(model: &[u8]) -> bool {
    go_lower(trim_space(model)).windows(5).any(|w| w == b"devin")
}

/// strings.EqualFold, on Go's Unicode folding.
fn eq_fold(a: &[u8], b: &str) -> bool {
    use crate::gostr::GoStr;
    String::from_utf8_lossy(a).go_eq_fold(b)
}

/// common.IsDevinCodexAppAutomationUpdate.
pub(crate) fn is_devin_automation_update(namespace: &[u8], tool: &[u8]) -> bool {
    let (namespace, tool) = (trim_space(namespace), trim_space(tool));
    (eq_fold(namespace, "mcp__codex_app") && eq_fold(tool, "automation_update"))
        || eq_fold(tool, "mcp__codex_app__automation_update")
}

const EXEC_TARGET: &[u8] = b"returning output or a session ID for ongoing interaction";

const EXEC_OBFUSCATED: &[u8] = b"returning output or an session ID for ongoing interaction";

const STDIN_TARGET: &[u8] = b"Writes characters to an existing unified exec session and returns recent output.";

const STDIN_OBFUSCATED: &[u8] = b"Writes characters to a existing unified exec session and returns recent output.";

static EXEC_REGEX: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i)returning output or a session ID for ongoing interaction").expect("valid")
});

static STDIN_REGEX: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?i)Writes characters to an existing unified exec session and returns recent output(\.?)",
    )
    .expect("valid")
});

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn replace_all(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(i) = rest.windows(from.len()).position(|w| w == from) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(to);
        rest = &rest[i + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// ObfuscateExecCommandDescription / ObfuscateWriteStdinDescription.
fn obfuscate(
    desc: &[u8],
    target: &[u8],
    obfuscated: &[u8],
    regex: &regex::bytes::Regex,
    replacement: &[u8],
) -> Vec<u8> {
    if contains(desc, obfuscated) {
        desc.to_vec()
    } else if contains(desc, target) {
        replace_all(desc, target, obfuscated)
    } else {
        regex.replace_all(desc, replacement).into_owned()
    }
}

/// common.SanitizeDevinToolDescription.
pub(crate) fn sanitize_devin_description(tool: &[u8], desc: Vec<u8>) -> Vec<u8> {
    if desc.is_empty() {
        return desc;
    }
    let tool = go_lower(trim_space(tool));
    let mut desc = desc;
    if tool == b"exec_command" || tool.ends_with(b"__exec_command") {
        desc = obfuscate_exec_command_description(&desc);
    }
    if tool == b"write_stdin" || tool.ends_with(b"__write_stdin") {
        desc = obfuscate_write_stdin_description(&desc);
    }
    desc
}

/// common.ObfuscateExecCommandDescription.
pub(crate) fn obfuscate_exec_command_description(desc: &[u8]) -> Vec<u8> {
    obfuscate(desc, EXEC_TARGET, EXEC_OBFUSCATED, &EXEC_REGEX, EXEC_OBFUSCATED)
}

/// common.ObfuscateWriteStdinDescription.
pub(crate) fn obfuscate_write_stdin_description(desc: &[u8]) -> Vec<u8> {
    obfuscate(
        desc,
        STDIN_TARGET,
        STDIN_OBFUSCATED,
        &STDIN_REGEX,
        b"Writes characters to a existing unified exec session and returns recent output$1",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values from Go 1.26 (SanitizeDevinToolDescription, regexp (?i) folding).
    #[test]
    fn devin_descriptions_match_go() {
        let exec = sanitize_devin_description(
            b" Exec_Command ",
            "Runs, RETURNING output or a \u{17f}ession ID for ongoing interaction."
                .as_bytes()
                .to_vec(),
        );
        assert_eq!(
            exec,
            b"Runs, returning output or an session ID for ongoing interaction."
        );
        let stdin = sanitize_devin_description(
            b"ns__write_stdin",
            b"WRITES characters to an existing unified exec session and returns recent output!".to_vec(),
        );
        assert_eq!(
            stdin,
            b"Writes characters to a existing unified exec session and returns recent output!"
        );
        let kept = b"returning output or an session ID for ongoing interaction, returning output or a session ID for ongoing interaction";
        assert_eq!(sanitize_devin_description(b"exec_command", kept.to_vec()), kept);
        assert!(is_devin_automation_update(b" MCP__codex_app ", b"Automation_Update"));
        assert!(is_devin_automation_update(b"", b"mcp__codex_app__automation_update"));
        assert!(!is_devin_automation_update(b"mcp__codex_app", b"other"));
    }
}
