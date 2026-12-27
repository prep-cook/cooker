//! Sensitive-word obfuscation.

use super::*;
use crate::json::stringify;

/// Case-insensitive literal matcher, longest words first (`BuildSensitiveWordMatcher`).
pub(crate) struct SensitiveWords(regex::Regex);

impl SensitiveWords {
    pub fn new(words: &[String]) -> Option<Self> {
        let mut valid: Vec<&str> = words
            .iter()
            .map(|w| w.trim())
            .filter(|w| w.chars().count() >= 2 && !w.contains('\u{200B}'))
            .collect();
        if valid.is_empty() {
            return None;
        }
        // Go's sort.Slice is not stable; equal-length order cannot change which
        // text matches because alternatives of equal length cannot both match at
        // one position unless they are equal ignoring case.
        valid.sort_by_key(|w| std::cmp::Reverse(w.len()));
        let pattern = format!(
            "(?i){}",
            valid.iter().map(|w| regex::escape(w)).collect::<Vec<_>>().join("|")
        );
        regex::Regex::new(&pattern).ok().map(Self)
    }

    fn apply(&self, text: &str) -> String {
        self.0
            .replace_all(text, |c: &regex::Captures<'_>| {
                let word = &c[0];
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) if !word.contains('\u{200B}') && first.len_utf8() < word.len() => {
                        format!("{first}\u{200B}{}", chars.as_str())
                    }
                    _ => word.to_owned(),
                }
            })
            .into_owned()
    }

    /// `ObfuscateSensitiveWords`: system (except billing) and message text.
    pub fn obfuscate(&self, body: &str) -> String {
        // Each changed string: where its value lies in `body`, and the literal replacing it.
        let mut edits = Vec::new();
        let mut edit = |value: &rawjson::Value| {
            let text = value.str();
            let out = self.apply(text);
            if out != text
                && let Some(start) = rawjson::offset(body, value)
            {
                edits.push((start, start + value.json().len(), stringify(out.as_bytes())));
            }
        };
        let system = rawjson::get(body, "system");
        match system.kind() {
            gjson::Kind::Array => {
                for block in system.array() {
                    if block.get("type").str() == "text" && !block.get("text").str().starts_with(BILLING_PREFIX) {
                        edit(&block.get("text"));
                    }
                }
            }
            gjson::Kind::String if !system.str().starts_with(BILLING_PREFIX) => edit(&system),
            _ => {}
        }
        for message in rawjson::get(body, "messages").items() {
            let content = message.get("content");
            match content.kind() {
                gjson::Kind::String => edit(&content),
                gjson::Kind::Array => {
                    for block in content.array() {
                        if block.get("type").str() == "text" {
                            edit(&block.get("text"));
                        }
                    }
                }
                _ => {}
            }
        }
        if edits.is_empty() {
            return body.to_owned();
        }
        // `messages` may come before `system`.
        edits.sort_unstable_by_key(|(start, ..)| *start);
        let mut out = Vec::with_capacity(body.len());
        let mut at = 0;
        for (start, end, literal) in edits {
            out.extend_from_slice(&body.as_bytes()[at..start]);
            out.extend_from_slice(&literal);
            at = end;
        }
        out.extend_from_slice(&body.as_bytes()[at..]);
        String::from_utf8_lossy(&out).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_words_split_first_rune() {
        let m = SensitiveWords::new(&["Proxy".into(), "x".into(), "proxy api".into()]).unwrap();
        assert_eq!(
            m.apply("my PROXY API and proxy"),
            "my P\u{200B}ROXY API and p\u{200B}roxy"
        );
    }

    #[test]
    fn every_message_and_system_block_is_obfuscated_in_place() {
        let body = |word: &str| {
            let text = format!(r#"{{"role":"user","content":"{word}"}}"#);
            let blocks = format!(r#"{{"role":"user","content":[{{"type":"text","text":"a \"{word}\""}}]}}"#);
            let messages = vec![format!("{text}, {blocks}"); 50_000].join(",");
            format!(r#"{{"messages":[{messages}], "system":[{{"type":"text","text":"{word}"}}]}}"#)
        };
        let m = SensitiveWords::new(&["secret".into()]).unwrap();
        assert_eq!(m.obfuscate(&body("secret")), body("s\u{200B}ecret"));
    }
}
