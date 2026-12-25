//! Go's canonical header map.

use super::*;

/// Go `textproto.CanonicalMIMEHeaderKey`.
pub(crate) fn canonical(name: &str) -> String {
    let valid = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !valid || name.is_empty() {
        return name.to_owned();
    }
    let mut upper = true;
    name.chars()
        .map(|c| {
            let out = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == '-';
            out
        })
        .collect()
}

/// A Go `http.Header`: canonical key → values, insertion order irrelevant.
#[derive(Clone, Default)]
pub(crate) struct GoHeader(Vec<(String, Vec<String>)>);

impl std::fmt::Debug for GoHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = self.0.iter().map(|(name, values)| {
            let values: Vec<&str> = values.iter().map(|v| crate::redact::header(name, v)).collect();
            (name, values)
        });
        f.debug_map().entries(shown).finish()
    }
}

impl GoHeader {
    fn idx(&self, key: &str) -> Option<usize> {
        self.0.iter().position(|(k, _)| k == key)
    }
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let key = canonical(name);
        match self.idx(&key) {
            Some(i) => self.0[i].1 = vec![value.into()],
            None => self.0.push((key, vec![value.into()])),
        }
    }
    pub fn add(&mut self, name: &str, value: impl Into<String>) {
        let key = canonical(name);
        match self.idx(&key) {
            Some(i) => self.0[i].1.push(value.into()),
            None => self.0.push((key, vec![value.into()])),
        }
    }
    pub fn del(&mut self, name: &str) {
        let key = canonical(name);
        self.0.retain(|(k, _)| *k != key);
    }
    pub fn get(&self, name: &str) -> &str {
        self.idx(&canonical(name))
            .and_then(|i| self.0[i].1.first())
            .map(String::as_str)
            .unwrap_or_default()
    }
    /// Raw key rename after assembly (`applyClaudeWireHeaderCasing`).
    pub(super) fn rename(&mut self, from: &str, to: &str) {
        if let Some(i) = self.idx(from) {
            self.0[i].0 = to.to_owned();
        }
    }
    pub fn entries(&self) -> &[(String, Vec<String>)] {
        &self.0
    }
}

/// `misc.EnsureHeader`: incoming value, else existing, else default.
pub(super) fn ensure(target: &mut GoHeader, incoming: &HeaderMap, key: &str, default: &str) {
    let value = incoming
        .get(key)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim();
    if !value.is_empty() {
        target.set(key, value);
        return;
    }
    if !target.get(key).trim().is_empty() {
        return;
    }
    if !default.trim().is_empty() {
        target.set(key, default.trim());
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn debug_output_holds_no_credential_header() {
        let mut headers = GoHeader::default();
        headers.set("x-api-key", "SEKRET");
        headers.set("authorization", "Bearer SEKRET");
        headers.set("user-agent", "shown");
        let text = format!("{headers:?}");
        assert!(!text.contains("SEKRET") && text.contains("shown"), "{text}");
    }
}
