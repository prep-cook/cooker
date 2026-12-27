//! Go `SanitizeUpstreamErrorSummary` (sdk/cliproxy/auth/selector.go): strips credentials,
//! tokens and filesystem paths from upstream error text before it reaches a client, and
//! bounds the result to 256 runes.

use std::sync::LazyLock;

use regex::Regex;

/// Compiles a Go RE2 pattern. Go's `\s` is `[\t\n\f\r ]` and its `\b` is an ASCII word
/// boundary; Rust's are Unicode-aware, so both are rewritten.
fn go(pattern: &str) -> Regex {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut in_class = false;
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('s') if in_class => out.push_str(r"\t\n\f\r "),
                Some('s') => out.push_str(r"[\t\n\f\r ]"),
                Some('b') if !in_class => out.push_str(r"(?-u:\b)"),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                in_class = true;
                out.push(c);
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    Regex::new(&out).expect("valid Go sanitizer pattern")
}

macro_rules! pattern {
    ($name:ident, $re:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| go($re));
    };
}

pattern!(
    SCHEME_AUTH,
    r"(?i)((?:[A-Za-z0-9.+_\-]+:)?//)(?:[^:\s/@]+:[^@\s]+|[^@\s/]+)@"
);
pattern!(
    QUERY_PARAM,
    r"(?i)([?&][A-Za-z0-9_.-]*(?:key|token|secret|password|auth|sig|signature)=)[^&\s,\r\n;]+"
);
pattern!(COOKIE, r"(?i)\b(?:set-)?cookie\s*:[^\r\n]+");
pattern!(AUTH_HEADER, r"(?i)\bauthorization\s*[:=]\s*[^\r\n]+");
pattern!(
    NATURAL_SECRET,
    r#"(?i)\b([A-Za-z0-9_.-]*(?:api[ _-]?key|access[ _-]?token|client[ _-]?secret|private[ _-]?key|secret[ _-]?key|password|secret|token|credentials?|sessionid))\s*(?:(?:is|was|provided|used)?\s*[:= ]\s*|\s+is\s+|\s+was\s+|\s+provided\s+|\s+)(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|(?:[^\r\n;,|]+?(?:\s+(?:and|with|for|via)\s+|[,;|]|\r|\n|$)|[^\r\n;,|]+))"#
);
pattern!(
    KV,
    r#"(?i)((?:'|")?(?:[A-Za-z0-9_.-]*(?:key|token|secret|password|credential|credentials|bearer|sessionid|auth|signature|sig))(?:'|")?\s*[=:]\s*)(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|(?:[^\r\n;,|]+?(?:\s+(?:and|with|for|via)\s+|[,;|]|\r|\n|$)|[^\r\n;,|]+))"#
);
pattern!(
    INVALID_TOKEN,
    r#"(?i)\b(invalid|bad|expired|unknown)\s+(?:api\s+key|access\s+token|refresh\s+token|token|key|secret|password|credentials?|bearer)\s*(?:[:= ]\s*)?(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^\s,\r\n;]+)"#
);
pattern!(SK_KEY, r"\b(?:sk-[A-Za-z0-9._~+/=-]{6,}|ghp_[A-Za-z0-9._~+/=-]{6,})\b");
pattern!(BEARER, r"(?i)\b(?:bearer|basic)\s+[A-Za-z0-9._~+/=-]+");
pattern!(DOUBLE_QUOTED_PATH, r#""/[^"\r\n]+""#);
pattern!(SINGLE_QUOTED_PATH, r"'/[^'\r\n]+'");
pattern!(BACKTICK_QUOTED_PATH, r"`/[^`\r\n]+`");
pattern!(PATH_CONNECTOR, r"(?i)\s+(to|from|into|onto|for|via|with|and)\s+/");
pattern!(
    UNIX_PATH_STANDARD,
    r#"(^|[\s\(\[\{<"';,=])(/(?:[^/\s\r\n"',;?#()<>{}\[\]]+(?:\s+[^/\s\r\n"',;?#()<>{}\[\]]+)*/)*[^/:\s\r\n"',;?#()<>{}\[\]]+(?::[^/:\s\r\n"',;?#()<>{}\[\]]+)?)"#
);
pattern!(
    FILE_EXT_PATH,
    r#"(^|[\s"'`(\[,;=])(/[^\s:\r\n"'`,;\])>]+(?:\s+[^\s:\r\n"'`,;\])>]+)*\.(?:json|yaml|yml|key|pem|txt|log|toml|conf|env|crt|cer))"#
);
pattern!(WINDOWS_PATH, r#"(?i)\b[A-Za-z]:\\[^\r\n:,;'"<>]+"#);
pattern!(WINDOWS_UNC_PATH, r#"\\\\[^\r\n:,;'"<>]+\\[^\r\n:,;'"<>]+"#);
// Where the path rules above can take a `/` as the start of a path.
pattern!(PATH_START, r#"(^|[\s\(\[\{<"'`;,=])/"#);

const KNOWN_ERRORS: [&str; 17] = [
    "permission denied",
    "no such file",
    "file not found",
    "access denied",
    "operation not permitted",
    "denied",
    "read-only",
    "is a directory",
    "not a directory",
    "cannot find",
    "no space",
    "connection refused",
    "timeout",
    "failed",
    "error",
    "not supported",
    "invalid argument",
];

/// Runes of an error text that [`summary`] reads: an error body can be 16 MiB.
const READ: usize = 8 << 10;
/// Runes of a summary.
const KEPT: usize = 256;

/// Go `SanitizeUpstreamErrorSummary`.
pub fn summary(s: &str) -> String {
    let s = sanitized(readable(s.trim()));
    let runes = s.chars().count();
    if runes > KEPT {
        return s.chars().take(KEPT - 3).collect::<String>() + "...";
    }
    s
}

/// All of `s`, or of a text past [`READ`] runes what the cut cannot have split: not its last
/// word, which can be half a credential or a URL, and nothing of a path still open there. A path
/// can hold spaces and the rules need its end, so it goes from its first `/`, up to the cut.
fn readable(s: &str) -> &str {
    let Some((end, _)) = s.char_indices().nth(READ) else {
        return s;
    };
    let head = s[..end].trim_end_matches(|c: char| !c.is_whitespace() && c != '"');
    match PATH_START.find_iter(head).last() {
        // A line break, a double quote or a colon ends a path.
        Some(start) if !head[start.end()..].contains(['\r', '\n', '"', ':']) => &head[..start.end() - 1],
        _ => head,
    }
}

/// Go `sanitizeUpstreamErrorSummaryNoTruncate`, up to the piece that passes [`KEPT`] runes.
fn sanitized(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s.to_owned();
    loop {
        let s = without_marked_paths(&rest);
        // Connector-separated paths such as "copy /tmp/a to /tmp/b: denied": the text before
        // the first connector holds none, and the path after it starts the next piece.
        let Some(m) = PATH_CONNECTOR.find(&s) else {
            return out + &without_secrets(s);
        };
        out += &without_secrets(without_marked_paths(&s[..m.start()]));
        out += &s[m.start()..m.end() - 1];
        if out.chars().count() > KEPT {
            return out;
        }
        rest = format!("/{}", &s[m.end()..]);
    }
}

/// The URL, quoted path and Windows path rules.
fn without_marked_paths(s: &str) -> String {
    let s = s.trim();
    // Every URL drops its userinfo and query values first (owner ruling).
    let s = ck_provider::redact::urls_in(s);
    let mut s = SCHEME_AUTH.replace_all(&s, "${1}[REDACTED_AUTH]@").into_owned();
    s = QUERY_PARAM.replace_all(&s, "${1}[REDACTED]").into_owned();
    s = DOUBLE_QUOTED_PATH.replace_all(&s, r#""[REDACTED_PATH]""#).into_owned();
    s = SINGLE_QUOTED_PATH.replace_all(&s, "'[REDACTED_PATH]'").into_owned();
    s = BACKTICK_QUOTED_PATH.replace_all(&s, "`[REDACTED_PATH]`").into_owned();
    s = WINDOWS_PATH.replace_all(&s, "[REDACTED_PATH]").into_owned();
    WINDOWS_UNC_PATH.replace_all(&s, "[REDACTED_PATH]").into_owned()
}

/// The path rules for text without a connector, then the secret rules.
fn without_secrets(mut s: String) -> String {
    // A path before the error delimiter: the first known error, else the first ": ".
    // ponytail: ASCII lowercasing keeps byte offsets aligned; Go lowers Unicode too.
    let lower = s.to_ascii_lowercase();
    let colon = KNOWN_ERRORS
        .iter()
        .filter_map(|word| lower.find(&format!(": {word}")))
        .min()
        .or_else(|| s.find(": "));
    if let Some(colon) = colon {
        let (prefix, suffix) = s.split_at(colon);
        if let Some(slash) = path_start(prefix.as_bytes()) {
            let lead = &prefix[..slash];
            let mut path = &prefix[slash..];
            let trail_start = path.trim_end_matches([')', ']', '}', '>']).len();
            let trail = &path[trail_start..];
            path = &path[..trail_start];
            let path = if path.contains(" /") {
                vec!["[REDACTED_PATH]"; path.split(" /").count()].join(" ")
            } else {
                "[REDACTED_PATH]".to_owned()
            };
            s = format!("{lead}{path}{trail}{suffix}");
        }
    }

    for _ in 0..3 {
        let next = UNIX_PATH_STANDARD.replace_all(&s, "${1}[REDACTED_PATH]").into_owned();
        if next == s {
            break;
        }
        s = next;
    }
    s = FILE_EXT_PATH.replace_all(&s, "${1}[REDACTED_PATH]").into_owned();
    s = COOKIE.replace_all(&s, "Cookie: [REDACTED]").into_owned();
    s = AUTH_HEADER.replace_all(&s, "Authorization: [REDACTED]").into_owned();
    s = SK_KEY.replace_all(&s, "sk-[REDACTED]").into_owned();
    s = BEARER.replace_all(&s, "Bearer [REDACTED]").into_owned();
    s = INVALID_TOKEN.replace_all(&s, "${1} token [REDACTED]").into_owned();
    s = NATURAL_SECRET.replace_all(&s, "${1}: [REDACTED]").into_owned();
    KV.replace_all(&s, "${1}[REDACTED]").into_owned()
}

/// The first `/` that starts a path: not part of `//` or a URL scheme, and at the start
/// or after whitespace or an opening delimiter.
fn path_start(prefix: &[u8]) -> Option<usize> {
    (0..prefix.len()).find(|&i| {
        if prefix[i] != b'/' {
            return false;
        }
        if i > 0 && prefix[i - 1] == b'/' {
            return false;
        }
        let head = &prefix[..i];
        if i >= 6 && (head.ends_with(b"http:/") || head.ends_with(b"https:/") || head.ends_with(b"://")) {
            return false;
        }
        i == 0
            || matches!(
                prefix[i - 1],
                b' ' | b'\t' | b'(' | b'[' | b'{' | b'<' | b'"' | b'\'' | b'`' | b'='
            )
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// Goldens from Go `SanitizeUpstreamErrorSummary` and `ExtractUpstreamErrorSummary`
    /// (tests/reference/server/main.go).
    fn golden(section: &str) -> Vec<(String, String)> {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/server_go.json")).unwrap();
        fixture[section]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["in"].as_str().unwrap().to_owned(),
                    p["out"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn sanitize_matches_go() {
        let cases = golden("sanitize");
        assert!(cases.len() > 40);
        for (input, expected) in cases {
            let got = super::summary(&input);
            // A word that may hold a credential prints as the placeholder before Go's
            // rules run (owner ruling), so those inputs no longer match Go.
            if ck_provider::redact::urls_in(&input) == input {
                assert_eq!(got, expected, "input: {input:?}");
            } else {
                assert_eq!(ck_provider::redact::urls_in(&got), got, "input: {input:?}");
            }
        }
    }

    /// URLs in an upstream summary are redacted before Go's own rules run.
    #[test]
    fn summary_urls_are_redacted_first() {
        for (input, want) in [
            (
                r#"Post "http://127.0.0.1/v1?beta=sk-review-secret": dial tcp 127.0.0.1:1: i/o timeout"#,
                r#"Post "<redacted url>": dial tcp 127.0.0.1:1: i/o timeout"#,
            ),
            (
                r#"Post "http://127.0.0.1/v1#sk-review-secret": EOF"#,
                r#"Post "<redacted url>": EOF"#,
            ),
        ] {
            assert_eq!(crate::inference::dispatch::upstream_summary(input), want);
        }
    }

    /// Each connector starts a new piece; a megabyte of them reads like a hundred.
    #[test]
    fn many_connected_paths_read_like_a_few() {
        let few = super::summary(&" to /x".repeat(100));
        assert_eq!(few.chars().count(), 256);
        assert!(!few.contains("/x"), "{few}");
        assert_eq!(super::summary(&" to /x".repeat(200_000)), few);
        assert_eq!(
            super::summary("copy /tmp/a to /tmp/b"),
            "copy [REDACTED_PATH] to [REDACTED_PATH]"
        );
    }

    /// The read limit falls inside a path with spaces, or inside a word: none of either shows.
    #[test]
    fn what_the_read_limit_cuts_does_not_show() {
        let folders = "annual figures ".repeat(600);
        for quote in ["", "\""] {
            let text = format!("open {quote}/srv/My Files/{folders}/report.json{quote}: permission denied");
            assert_eq!(super::summary(&text), format!("open {quote}").trim());
        }
        assert_eq!(super::summary(&format!("saw {}", "x".repeat(9_000))), "saw");
        // A path that ended before the cut stays, redacted, with what followed it.
        let ended = format!("open /a/b: denied {}", "x".repeat(9_000));
        assert_eq!(super::summary(&ended), "open [REDACTED_PATH]: denied");
    }

    #[test]
    fn extract_matches_go() {
        for (input, expected) in golden("extract") {
            assert_eq!(
                crate::inference::dispatch::upstream_summary(&input),
                expected,
                "input: {input:?}"
            );
        }
    }
}
