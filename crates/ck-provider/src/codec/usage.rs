use super::{
    Result,
    document::{Document, Value},
    encode::Encoder,
};

#[derive(Clone, Copy, Default)]
enum Count {
    #[default]
    Missing,
    Null,
    Known(u64),
}

/// Supplied null invalidates a count; only omission retains the previous snapshot.
#[derive(Clone, Copy, Default)]
pub struct Usage {
    counts: [Count; 15],
    seen: bool,
    total_reported: bool,
}

const FIELDS: [&str; 9] = [
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "input_audio_tokens",
    "output_audio_tokens",
    "input_uncached_tokens",
];

const DETAILS: [&str; 6] = [
    "accepted_prediction_tokens",
    "rejected_prediction_tokens",
    "input_text_tokens",
    "output_text_tokens",
    "input_image_tokens",
    "output_image_tokens",
];

impl Usage {
    pub fn seen(&self) -> bool {
        self.seen
    }
    /// xAI deferred replies also use the Responses spelling for some Chat usage fields.
    pub(crate) fn update_deferred_chat(&mut self, doc: &Document, usage: usize) -> Result<bool> {
        let mut next = *self;
        next.apply_chat(doc, usage)?;
        for (slot, primary, alternate) in [
            (0, "prompt_tokens", "input_tokens"),
            (1, "completion_tokens", "output_tokens"),
        ] {
            if doc.member(usage, primary)?.is_none()
                && let Some(node) = doc.member(usage, alternate)?
            {
                next.set(doc, slot, node)?;
            }
        }
        for (slot, names) in [
            (
                3,
                &[
                    ("prompt_tokens_details", "cached_tokens"),
                    ("input_tokens_details", "cached_tokens"),
                ][..],
            ),
            (
                4,
                &[
                    ("input_tokens_details", "cache_creation_tokens"),
                    ("input_tokens_details", "cache_write_tokens"),
                    ("prompt_tokens_details", "cache_creation_tokens"),
                    ("prompt_tokens_details", "cache_write_tokens"),
                ][..],
            ),
            (
                5,
                &[
                    ("completion_tokens_details", "reasoning_tokens"),
                    ("output_tokens_details", "reasoning_tokens"),
                ][..],
            ),
        ] {
            for &(group, key) in names {
                if let Some(details) = doc.member(usage, group)?
                    && matches!(doc.node(details)?.value, Value::Object)
                    && let Some(node) = doc.member(details, key)?
                {
                    next.set(doc, slot, node)?;
                    break;
                }
            }
        }
        next.derive_total()?;
        // Reasoning tokens alone charge nothing, so they must not use up the job's one charge.
        let mut reported =
            (next.counts.iter().enumerate()).any(|(slot, count)| slot != 5 && matches!(count, Count::Known(_)));
        for key in ["cost_in_usd_ticks", "cost_in_nano_usd"] {
            if let Some(node) = doc.member(usage, key)?
                && doc.unsigned(node).is_ok()
            {
                reported = true;
            }
        }
        *self = next;
        Ok(reported)
    }
    pub fn update_chat(&mut self, doc: &Document, usage: usize) -> Result<()> {
        let mut next = *self;
        next.apply_chat(doc, usage)?;
        *self = next;
        Ok(())
    }

    fn apply_chat(&mut self, doc: &Document, usage: usize) -> Result<()> {
        if matches!(doc.node(usage)?.value, Value::Null) {
            self.seen = true;
            self.counts.fill(Count::Null);
            self.total_reported = true;
            return Ok(());
        }
        self.seen = true;
        for (slot, name) in [(0, "prompt_tokens"), (1, "completion_tokens"), (2, "total_tokens")] {
            if let Some(node) = doc.member(usage, name)? {
                self.set(doc, slot, node)?;
                if slot == 2 {
                    self.total_reported = true;
                }
            }
        }
        for (name, fields) in [
            (
                "prompt_tokens_details",
                &[
                    (3, "cached_tokens"),
                    (4, "cache_write_tokens"),
                    (6, "audio_tokens"),
                    (8, "uncached_tokens"),
                    (11, "text_tokens"),
                    (13, "image_tokens"),
                ][..],
            ),
            (
                "completion_tokens_details",
                &[
                    (5, "reasoning_tokens"),
                    (7, "audio_tokens"),
                    (9, "accepted_prediction_tokens"),
                    (10, "rejected_prediction_tokens"),
                    (12, "text_tokens"),
                    (14, "image_tokens"),
                ][..],
            ),
        ] {
            if let Some(details) = doc.member(usage, name)? {
                if matches!(doc.node(details)?.value, Value::Null) {
                    for &(slot, _) in fields {
                        self.counts[slot] = Count::Null;
                    }
                } else {
                    for &(slot, field) in fields {
                        if let Some(node) = doc.member(details, field)? {
                            self.set(doc, slot, node)?;
                        }
                    }
                }
            }
        }
        self.flat_reasoning(doc, usage)?;
        self.derive_total()
    }
    /// SGLang reports the reasoning tokens beside the totals; a nested count wins. A value
    /// that is neither a count nor null is left out, as an unknown field is.
    fn flat_reasoning(&mut self, doc: &Document, usage: usize) -> Result<()> {
        let Some(node) = doc.member(usage, "reasoning_tokens")? else {
            return Ok(());
        };
        if let Some(details) = doc.member(usage, "completion_tokens_details")?
            && matches!(doc.node(details)?.value, Value::Object)
            && doc.member(details, "reasoning_tokens")?.is_some()
        {
            return Ok(());
        }
        if matches!(doc.node(node)?.value, Value::Null) {
            self.counts[5] = Count::Null;
        } else if let Ok(count) = doc.unsigned(node) {
            self.counts[5] = Count::Known(count);
        }
        Ok(())
    }
    fn derive_total(&mut self) -> Result<()> {
        if !self.total_reported {
            self.counts[2] = match (self.counts[0], self.counts[1]) {
                (Count::Known(a), Count::Known(b)) => Count::Known(a.checked_add(b).ok_or(super::Error::Schema)?),
                _ => Count::Missing,
            };
        }
        Ok(())
    }
    fn set(&mut self, doc: &Document, slot: usize, node: usize) -> Result<()> {
        self.counts[slot] = if matches!(doc.node(node)?.value, Value::Null) {
            Count::Null
        } else {
            Count::Known(doc.unsigned(node)?)
        };
        Ok(())
    }
    pub fn write(
        &self,
        e: &mut Encoder<'_, '_>,
        final_snapshot: bool,
        native: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        e.bytes(b"{\"native\":{\"protocol\":\"chat\",\"value\":")?;
        native(e)?;
        e.bytes(b"},\"final\":")?;
        e.bytes(if final_snapshot { b"true" } else { b"false" })?;
        for (index, count) in self.counts[..FIELDS.len()].iter().enumerate() {
            if let Count::Known(value) = count {
                e.bytes(b",")?;
                e.string(FIELDS[index])?;
                e.bytes(b":")?;
                e.unsigned(*value)?;
            }
        }
        let mut first = true;
        for (name, count) in DETAILS.iter().zip(&self.counts[FIELDS.len()..]) {
            if let Count::Known(value) = count {
                e.bytes(if first { b",\"details\":{" } else { b"," })?;
                first = false;
                e.string(name)?;
                e.bytes(b":")?;
                e.unsigned(*value)?;
            }
        }
        if !first {
            e.bytes(b"}")?;
        }
        if !self.total_reported && matches!(self.counts[2], Count::Known(_)) {
            e.bytes(b",\"derived\":[\"total_tokens\"]")?;
        }
        e.bytes(b"}")
    }
}
