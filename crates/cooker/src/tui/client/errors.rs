//! Error text that comes from the server, which never shows the management key in use.

use serde_json::Value;

use super::Client;

impl Client {
    /// Go's `HTTP <code>: <body>`, with every URL in the body redacted (owner ruling):
    /// the body is an upstream error the TUI displays. An `/admin` error shows its detail.
    pub(super) fn http_error(&self, code: u16, data: &[u8]) -> String {
        let answer: Option<Value> = serde_json::from_slice(data).ok();
        let text = match answer.as_ref().and_then(|b| b.pointer("/errors/0/detail")?.as_str()) {
            Some(detail) => detail.into(),
            None => String::from_utf8_lossy(ck_provider::gostr::trim_space(data)),
        };
        let shown = ck_provider::redact::urls_in(&text);
        // A terminal would obey escape sequences in the server's text.
        let shown = self.without_key(&text, &shown).replace(char::is_control, " ");
        format!("HTTP {code}: {shown}")
    }

    /// `shown`, what may be printed of the server's `text`, without the management key.
    /// The key is cut out only where nothing else is redacted. Otherwise all is withheld:
    /// cutting could bring back redacted text, and redaction could leave part of the key.
    pub(super) fn without_key(&self, text: &str, shown: &str) -> String {
        let key = self.secret();
        // A JSON body may spell the key with escapes; written again it has one spelling.
        let spelled = Value::from(key.as_str()).to_string();
        let holds = |text: &str| {
            text.contains(&key)
                || serde_json::from_str::<Value>(text)
                    .is_ok_and(|body| body.to_string().contains(&spelled[1..spelled.len() - 1]))
        };
        if key.is_empty() || !holds(text) {
            return shown.to_owned();
        }
        let cut = text.replace(&key, ck_provider::redact::MASK);
        if shown == text && !holds(&cut) {
            cut
        } else {
            ck_provider::redact::MASK.to_owned()
        }
    }
}
