//! The encrypted reasoning a request replays and who vouches for it.
use super::super::super::is;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
};
use crate::signature;

/// A cursor over `x_ck.replay`. Encrypted parts name their entries in increasing order, so one
/// walk serves the whole request; entries whose part was deleted are passed over.
pub(super) struct Replay {
    pub(super) next: Option<usize>,
    pub(super) index: u64,
}
impl Replay {
    /// Entry `wanted`, which must be bound to `message`.
    pub(super) fn seek(&mut self, doc: &Document, wanted: u64, message: usize) -> Result<usize> {
        while self.index < wanted {
            self.next = doc.node(self.next.ok_or(Error::Schema)?)?.next;
            self.index += 1;
        }
        let entry = self.next.filter(|_| self.index == wanted).ok_or(Error::Schema)?;
        if doc.origin(entry)?.map(|(parent, _)| parent) != Some(message) {
            return Err(Error::Schema);
        }
        Ok(entry)
    }
}
/// Who vouches for the encrypted reasoning of a message.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Provenance {
    /// No encrypted part, or one no producer tagged in a form any destination may read.
    None,
    /// A producer tag: history the server stored and `codec::provenance::admit` admitted for
    /// this attempt's account (Settled 73).
    Producer,
    /// No producer tag, and a form only the Antigravity steps read.
    AntigravityForm,
}

/// The provenance of `message`'s encrypted parts. A client replaying an item itself sends no
/// tag (the owner cut the signed envelope on 2026-11-15).
pub(super) fn provenance(doc: &Document, message: usize, content: usize, replay: &mut Replay) -> Result<Provenance> {
    if !matches!(doc.node(content)?.value, Value::Array) {
        return Ok(Provenance::None);
    }
    let mut provenance = Provenance::None;
    for part in doc.children(content)? {
        if is(doc, part, "type", "encrypted")? {
            let entry = replay.seek(doc, doc.unsigned(doc.required(part, "replay_index")?)?, message)?;
            if doc.member(entry, "producer")?.is_some() {
                provenance = Provenance::Producer;
            } else if antigravity_reasoning(doc, doc.required(entry, "signature")?)? {
                return Ok(Provenance::AntigravityForm);
            }
        }
    }
    Ok(provenance)
}

/// Whether string `value` is Antigravity reasoning: a Claude thinking signature, which reaches a
/// Responses client only from Antigravity, or one of CLIProxyAPI's Antigravity carriers and
/// compaction capsules. Only a value that can be a Claude signature is copied out to be checked.
fn antigravity_reasoning(doc: &Document, value: usize) -> Result<bool> {
    const PREFIXES: [&str; 3] = [
        "cpa-gemini-responses-carrier-v1:",
        "cpa-gemini-carrier-v1:",
        "cpa-ag-compact-v1:",
    ];
    let mut chars = doc.chars(value)?;
    let mut text = String::new();
    while text.len() < PREFIXES[0].len() {
        let Some(c) = chars.next_scalar()? else { break };
        // Leading whitespace is passed over: a value may be megabytes of it.
        if !text.is_empty() || !c.is_whitespace() {
            text.push(c);
        }
    }
    if PREFIXES.iter().any(|p| text.starts_with(p)) {
        return Ok(true);
    }
    if !text.starts_with("claude#") && !text.starts_with(['C', 'E', 'Q', 'R']) {
        return Ok(false);
    }
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(signature::detect_provider(&text) == signature::Provider::Claude)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::chat::request::scale_tests::with_document;

    /// Trimming the whitespace again after every character would take hours.
    #[test]
    fn leading_whitespace_is_skipped_once() {
        let blank = " ".repeat(4 * 1024 * 1024);
        for (tail, carrier) in [("", false), ("cpa-gemini-carrier-v1:x", true)] {
            let input = serde_json::json!({"value": format!("{blank}{tail}")});
            with_document(&input, |doc, _| {
                let value = doc.required(doc.root(), "value")?;
                assert_eq!(antigravity_reasoning(&doc, value)?, carrier);
                Ok(())
            })
            .unwrap();
        }
    }
}
