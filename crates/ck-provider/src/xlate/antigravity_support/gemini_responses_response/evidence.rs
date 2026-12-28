//! Response evidence, identity, usage and terminal state.

use super::*;
use crate::codec::gemini::response::FinishCause;

/// What the stream has seen of one function call across repeated snapshots.
#[derive(Default)]
pub(super) struct Evidence {
    pub(super) part_index: i64,
    pub(super) has_part_index: bool,
    pub(super) apply_patch: bool,
    pub(super) raw_name: Vec<u8>,
    pub(super) upstream_id: Vec<u8>,
    pub(super) input: String,
    pub(super) has_input: bool,
    pub(super) err: Option<String>,
    pub(super) patch_call: Option<CallState>,
}

impl Evidence {
    pub(super) fn record_error(&mut self, err: impl Into<String>) {
        if self.err.is_none() {
            self.err = Some(err.into());
        }
    }
}

/// Evidence keyed by explicit part index, upstream ID or (for nameless unkeyed snapshots)
/// arrival; several keys may share one call.
#[derive(Default)]
pub(super) struct EvidenceLog {
    pub(super) items: Vec<Evidence>,
    pub(super) keys: HashMap<Vec<u8>, usize>,
}

impl EvidenceLog {
    /// geminiPendingIdentityError: with apply_patch declared, a call that never got a name.
    pub(super) fn pending_identity_error(&self, identities: &HashMap<Vec<u8>, Identity>) -> Option<String> {
        if !identities.values().any(|i| i.apply_patch) {
            return None;
        }
        self.keys
            .values()
            .map(|&i| &self.items[i])
            .find(|e| e.raw_name.is_empty())
            .map(|e| {
                e.err
                    .clone()
                    .unwrap_or_else(|| "unresolved Gemini apply_patch call identity".into())
            })
    }
}

/// The identity of an upstream call: the declared tool, else the sanitized-name reversal.
pub(super) fn resolve_identity(
    identities: &HashMap<Vec<u8>, Identity>,
    sanitized: Option<&HashMap<Vec<u8>, Vec<u8>>>,
    raw_name: &[u8],
) -> Identity {
    identities.get(raw_name).cloned().unwrap_or_else(|| Identity {
        name: restore_sanitized_tool_name(sanitized, raw_name),
        ..Default::default()
    })
}

pub(super) struct CompletedMessage {
    pub(super) id: Vec<u8>,
    pub(super) text: Vec<u8>,
    pub(super) status: &'static str,
    pub(super) annotations: Vec<Vec<u8>>,
}

/// geminiResponsesUsage (Go 5ec31442): Gemini usage frames are cumulative snapshots,
/// so each field keeps its latest value across `usageMetadata` and `cpaUsageMetadata`.
#[derive(Default)]
pub(super) struct Usage {
    pub(super) present: bool,
    pub(super) prompt: i64,
    pub(super) candidates: i64,
    pub(super) thoughts: i64,
    pub(super) tool_use: i64,
    /// 0 while the upstream has not sent one for the counts so far.
    total: i64,
    pub(super) cached: i64,
}

impl Usage {
    pub(super) fn merge(&mut self, root: &Res<'_>) -> bool {
        let mut metadata = root.get("usageMetadata");
        if !metadata.exists() {
            metadata = root.get("cpaUsageMetadata");
        }
        if !metadata.exists() {
            return false;
        }
        self.present = true;
        let before = (self.input(), self.output());
        for (name, value) in [
            ("promptTokenCount", &mut self.prompt),
            ("candidatesTokenCount", &mut self.candidates),
            ("thoughtsTokenCount", &mut self.thoughts),
            ("toolUsePromptTokenCount", &mut self.tool_use),
            ("cachedContentTokenCount", &mut self.cached),
        ] {
            let v = metadata.get(name);
            if v.exists() {
                *value = v.int();
            }
        }
        let total = metadata.get("totalTokenCount").int();
        if total != 0 || before != (self.input(), self.output()) {
            self.total = total;
        }
        true
    }

    fn input(&self) -> i64 {
        self.prompt.wrapping_add(self.tool_use)
    }

    fn output(&self) -> i64 {
        self.candidates.wrapping_add(self.thoughts)
    }

    pub(super) fn json(&self) -> Vec<u8> {
        let mut out = br#"{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}"#.to_vec();
        let (input, output) = (self.input(), self.output());
        let total = match self.total {
            0 => input.wrapping_add(output),
            total => total,
        };
        gj::set_int(&mut out, "input_tokens", input);
        gj::set_int(&mut out, "input_tokens_details.cached_tokens", self.cached);
        gj::set_int(&mut out, "output_tokens", output);
        gj::set_int(&mut out, "output_tokens_details.reasoning_tokens", self.thoughts);
        gj::set_int(&mut out, "total_tokens", total);
        out
    }
}

pub(super) const MALFORMED_FUNCTION_CALL_ERROR: &str =
    r#"{"code":"server_error","message":"The upstream returned a malformed function call"}"#;

pub(super) const CONTENT_FILTER_DETAILS: &str = r#"{"reason":"content_filter"}"#;

pub(super) fn finish_reason<'a>(root: &Res<'a>) -> std::borrow::Cow<'a, [u8]> {
    if !root.get("candidates.0").exists() && crate::gemini_stream::prompt_blocked(root) {
        // A prompt block has no candidate to carry the filter finish reason.
        std::borrow::Cow::Borrowed(b"SAFETY")
    } else {
        root.get("candidates.0.finishReason").bytes()
    }
}

pub(super) fn terminal_state(finish_reason: &[u8]) -> (&'static str, &'static str, Option<&'static str>) {
    match FinishCause::from_wire(trim_space(finish_reason)) {
        FinishCause::Limit => (
            "response.incomplete",
            "incomplete",
            Some(r#"{"reason":"max_output_tokens"}"#),
        ),
        FinishCause::Filter => ("response.incomplete", "incomplete", Some(CONTENT_FILTER_DETAILS)),
        FinishCause::MalformedCall => ("response.failed", "failed", None),
        _ => ("response.completed", "completed", None),
    }
}

pub(super) fn output_status(response_status: &str) -> &str {
    if response_status == "failed" {
        "incomplete"
    } else {
        response_status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_answer_responses_count_tool_prompts() {
        let mut usage = Usage::default();
        usage.merge(&gj::parse(br#"{"cpaUsageMetadata":{"promptTokenCount":100,"toolUsePromptTokenCount":7,"cachedContentTokenCount":30}}"#));
        usage.merge(&gj::parse(
            br#"{"usageMetadata":{"candidatesTokenCount":50,"thoughtsTokenCount":20,"totalTokenCount":180}}"#,
        ));
        let json = usage.json();
        assert_eq!(
            [
                "input_tokens",
                "input_tokens_details.cached_tokens",
                "output_tokens",
                "total_tokens"
            ]
            .map(|path| gj::get(&json, path).int()),
            [107, 30, 70, 180],
        );
    }

    #[test]
    fn antigravity_answer_responses_total_describes_its_own_counts() {
        let total = |events: &[&str]| {
            let mut usage = Usage::default();
            for event in events {
                usage.merge(&gj::parse(format!(r#"{{"usageMetadata":{event}}}"#).as_bytes()));
            }
            gj::get(&usage.json(), "total_tokens").int()
        };
        let first = r#"{"promptTokenCount":3,"totalTokenCount":5}"#;
        assert_eq!(
            total(&[r#"{"promptTokenCount":100,"candidatesTokenCount":50,"totalTokenCount":null}"#]),
            150
        );
        assert_eq!(total(&[first, r#"{"candidatesTokenCount":1000}"#]), 1003);
        assert_eq!(total(&[first, r#"{"cachedContentTokenCount":2}"#]), 5);
        assert_eq!(total(&[first, r#"{"promptTokenCount":3}"#]), 5);
    }
}
