//! Sensitive-word obfuscation.

use super::*;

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
        let mut body = body.to_owned();
        let system = rawjson::get(&body, "system");
        match system.kind() {
            gjson::Kind::Array => {
                let edits: Vec<(String, String)> = system
                    .array()
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| b.get("type").str() == "text" && !b.get("text").str().starts_with(BILLING_PREFIX))
                    .filter_map(|(i, b)| {
                        let text = b.get("text").str().to_owned();
                        let out = self.apply(&text);
                        (out != text).then(|| (format!("system.{i}.text"), out))
                    })
                    .collect();
                for (path, text) in edits {
                    body = rawjson::set_str(&body, &path, &text);
                }
            }
            gjson::Kind::String if !system.str().starts_with(BILLING_PREFIX) => {
                let text = system.str().to_owned();
                let out = self.apply(&text);
                if out != text {
                    body = rawjson::set_str(&body, "system", &out);
                }
            }
            _ => {}
        }
        let count = rawjson::get(&body, "messages").items().len();
        for m in 0..count {
            let path = format!("messages.{m}.content");
            let content = rawjson::get(&body, &path).json().to_owned();
            let parsed = rawjson::parse(&content);
            match parsed.kind() {
                gjson::Kind::String => {
                    let out = self.apply(parsed.str());
                    if out != parsed.str() {
                        body = rawjson::set_str(&body, &path, &out);
                    }
                }
                gjson::Kind::Array => {
                    for (i, block) in parsed.array().iter().enumerate() {
                        if block.get("type").str() != "text" {
                            continue;
                        }
                        let text = block.get("text").str().to_owned();
                        let out = self.apply(&text);
                        if out != text {
                            body = rawjson::set_str(&body, &format!("{path}.{i}.text"), &out);
                        }
                    }
                }
                _ => {}
            }
        }
        body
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
}
