//! What the Antigravity pairs (`antigravity_*`, owner ruling 68-70: Antigravity keeps its pair
//! conversions as adapter internals) need from the other pair files, moved here verbatim. Each
//! source file re-exports its moved items.

pub(crate) mod claude_responses;
pub(crate) mod claude_responses_response;
pub(crate) mod gemini_chat_request;
pub(crate) mod gemini_chat_response;
pub(crate) mod gemini_gemini;
pub(crate) mod gemini_responses;
pub(crate) mod gemini_responses_response;
pub(crate) mod openai_claude;

/// `GoStream::report_usage_only` for a buffered answer: the usage in `answer`, which a pair
/// made of `upstream` for `client`, becomes the one the pair's stream reports.
pub(crate) fn report_buffered_usage(client: crate::format::Format, answer: &mut Vec<u8>, upstream: &[u8]) {
    match client {
        crate::format::Format::Claude => super::antigravity_claude_response::report_usage(answer, upstream),
        crate::format::Format::OpenAIResponse => gemini_responses_response::report_usage(answer, upstream),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    /// The Antigravity pairs and what they moved here.
    const SOURCES: [(&str, &str); 15] = [
        ("antigravity_chat.rs", include_str!("../antigravity_chat.rs")),
        (
            "antigravity_chat_response.rs",
            include_str!("../antigravity_chat_response.rs"),
        ),
        ("antigravity_claude.rs", include_str!("../antigravity_claude.rs")),
        (
            "antigravity_claude_response.rs",
            include_str!("../antigravity_claude_response.rs"),
        ),
        ("antigravity_gemini.rs", include_str!("../antigravity_gemini.rs")),
        (
            "antigravity_gemini_contents.rs",
            include_str!("../antigravity_gemini_contents.rs"),
        ),
        ("antigravity_responses.rs", include_str!("../antigravity_responses.rs")),
        ("claude_responses.rs", include_str!("claude_responses.rs")),
        (
            "claude_responses_response.rs",
            include_str!("claude_responses_response.rs"),
        ),
        ("gemini_chat_request.rs", include_str!("gemini_chat_request.rs")),
        ("gemini_chat_response.rs", include_str!("gemini_chat_response.rs")),
        ("gemini_gemini.rs", include_str!("gemini_gemini.rs")),
        ("gemini_responses.rs", include_str!("gemini_responses.rs")),
        (
            "gemini_responses_response.rs",
            include_str!("gemini_responses_response.rs"),
        ),
        ("openai_claude.rs", include_str!("openai_claude.rs")),
    ];

    /// The comma-separated parts of a `{...}` group up to its closing brace, nested groups
    /// kept inside their part.
    fn top_level(group: &str) -> Vec<&str> {
        let (mut parts, mut depth, mut start) = (Vec::new(), 0usize, 0);
        for (i, c) in group.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    parts.push(&group[start..i]);
                    return parts;
                }
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(&group[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        parts.push(&group[start..]);
        parts
    }

    /// Grep gate: nothing the Antigravity adapter runs refers to a pair file outside it, so step
    /// 2b can delete every other pair file. Only the shared helpers (`common`, `stream`,
    /// `thinking`, `responses_tools`, `gemini_web_search`, `mime`, `replay_cache`,
    /// `apply_patch`) and the adapter's own modules may be named.
    #[test]
    fn the_antigravity_pairs_reach_no_other_pair_file() {
        const ALLOWED: [&str; 9] = [
            "antigravity_",
            "common",
            "stream",
            "thinking",
            "responses_tools",
            "gemini_web_search",
            "mime",
            "replay_cache",
            "apply_patch",
        ];
        for (file, text) in SOURCES {
            for (at, _) in text.match_indices("crate::xlate::") {
                let rest = &text[at + "crate::xlate::".len()..];
                let modules: Vec<String> = match rest.strip_prefix('{') {
                    // A grouped import names its modules at the group's top level.
                    Some(group) => top_level(group)
                        .into_iter()
                        .map(|part| part.trim().split([':', ' ']).next().unwrap_or_default().to_owned())
                        .collect(),
                    None => vec![
                        rest.chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect(),
                    ],
                };
                for module in modules {
                    // Items of the module root (`Error`, `Registered`, ...) and `self`.
                    if module.is_empty() || module == "self" || module.chars().next().is_some_and(char::is_uppercase) {
                        continue;
                    }
                    assert!(
                        ALLOWED.iter().any(|allowed| module.starts_with(allowed)),
                        "{file} names crate::xlate::{module}"
                    );
                }
            }
        }
    }
}
