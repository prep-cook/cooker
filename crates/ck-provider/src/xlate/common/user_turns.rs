//! Dropped user turns and attachment kinds.

use super::*;

/// `UserTurnDrops`: a part a translation cannot send is dropped, but a user turn left
/// with nothing to send is refused (`UnsupportedPartError`, a request-scoped 400)
/// rather than forwarded empty. The first dropped type of the first emptied turn is
/// reported.
#[derive(Default)]
pub struct UserTurnDrops {
    turn: Option<String>,
    first: Option<String>,
}

impl UserTurnDrops {
    pub fn drop_part(&mut self, part_type: &str) {
        if self.turn.is_none() {
            self.turn = Some(part_type.to_owned());
        }
    }

    /// Closes the current user turn, which contributed `sendable` parts.
    pub fn end_turn(&mut self, sendable: usize) {
        let turn = self.turn.take();
        if sendable == 0 && self.first.is_none() {
            self.first = turn;
        }
    }

    pub fn result(&self) -> Result<(), crate::xlate::Error> {
        match &self.first {
            None => Ok(()),
            Some(t) if t.is_empty() => Err(crate::xlate::Error("unsupported content part".into())),
            Some(t) => Err(crate::xlate::Error(format!("unsupported content part: {t}"))),
        }
    }
}

/// `UserRun`: consecutive user content a target merges into one user turn.
#[derive(Default)]
pub struct UserRun {
    drops: UserTurnDrops,
    sendable: usize,
}

impl UserRun {
    pub fn add(&mut self) {
        self.sendable += 1;
    }

    pub fn drop_part(&mut self, part_type: &str) {
        self.drops.drop_part(part_type);
    }

    pub fn end(&mut self) {
        self.drops.end_turn(self.sendable);
        self.sendable = 0;
    }

    pub fn result(&self) -> Result<(), crate::xlate::Error> {
        self.drops.result()
    }
}

/// `IsInteractionsInstructionStep`: a developer or system step (or one inside such a
/// wrapper, `inherited`) is sent as user content but is not the user's own turn.
pub fn is_interactions_instruction_step(step: &Res<'_>, inherited: bool) -> bool {
    let mut name = go_lower(trim_space(&step.get("role").bytes()));
    if name.is_empty() {
        name = go_lower(trim_space(&step.get("type").bytes()));
    }
    match name.as_slice() {
        b"developer" | b"system" => true,
        b"user" | b"assistant" | b"model" | b"model_output" | b"thought" => false,
        _ => inherited,
    }
}

/// `InteractionsAttachmentType`: the type reported when an Interactions attachment
/// cannot be sent, or empty for text and parts that name nothing.
pub fn interactions_attachment_type(part: &Res<'_>) -> String {
    if !part.is_object() {
        return String::new();
    }
    let kind = go_lower(trim_space(&part.get("type").bytes()));
    if !kind.is_empty() {
        return if kind == b"text" {
            String::new()
        } else {
            String::from_utf8_lossy(&kind).into_owned()
        };
    }
    if part.get("inlineData").exists() || part.get("inline_data").exists() {
        return "inlineData".into();
    }
    if part.get("fileData").exists() || part.get("file_data").exists() {
        return "fileData".into();
    }
    String::new()
}

/// GeminiPartIsSendable: blank text is forwarded but gives the model nothing to read.
pub fn gemini_part_is_sendable(part: &[u8]) -> bool {
    let part = gj::parse(part);
    let text = part.get("text");
    !text.exists()
        || !trim_space(&text.bytes()).is_empty()
        || [
            "functionCall",
            "functionResponse",
            "inlineData",
            "inline_data",
            "fileData",
            "file_data",
        ]
        .iter()
        .any(|key| part.get(key).exists())
}

/// `IsHTTPURL`: Go's `url.Parse` succeeds, the host is non-empty and the scheme is http(s).
pub fn is_http_url(value: &[u8]) -> bool {
    // Go keeps invalid UTF-8 bytes; url.Parse accepts any byte >= 0x80 where it accepts
    // U+FFFD, and only the host's emptiness is read.
    let value = String::from_utf8_lossy(trim_space(value));
    ck_config::go_url::parse(&value)
        .is_some_and(|u| !u.host().is_empty() && matches!(u.scheme.as_str(), "http" | "https"))
}
