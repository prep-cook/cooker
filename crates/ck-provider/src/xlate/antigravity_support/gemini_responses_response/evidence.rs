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
    pub(super) total: i64,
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
        for (name, value) in [
            ("promptTokenCount", &mut self.prompt),
            ("candidatesTokenCount", &mut self.candidates),
            ("thoughtsTokenCount", &mut self.thoughts),
            ("toolUsePromptTokenCount", &mut self.tool_use),
            ("totalTokenCount", &mut self.total),
            ("cachedContentTokenCount", &mut self.cached),
        ] {
            let v = metadata.get(name);
            if v.exists() {
                *value = v.int();
            }
        }
        true
    }

    pub(super) fn json(&self) -> Vec<u8> {
        let mut out = br#"{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}"#.to_vec();
        let output = self.candidates.wrapping_add(self.thoughts);
        let total = match self.total {
            // A total the upstream left out is the sum of its counts, not a reported 0.
            0 => self.prompt.wrapping_add(self.tool_use).wrapping_add(output),
            total => total,
        };
        gj::set_int(&mut out, "input_tokens", self.prompt);
        gj::set_int(&mut out, "input_tokens_details.cached_tokens", self.cached);
        gj::set_int(&mut out, "output_tokens", output);
        gj::set_int(&mut out, "output_tokens_details.reasoning_tokens", self.thoughts);
        gj::set_int(&mut out, "total_tokens", total);
        out
    }
}

pub(super) const MALFORMED_FUNCTION_CALL_ERROR: &str =
    r#"{"code":"server_error","message":"The upstream returned a malformed function call"}"#;

pub(super) fn terminal_state(finish_reason: &[u8]) -> (&'static str, &'static str, Option<&'static str>) {
    match FinishCause::from_wire(trim_space(finish_reason)) {
        FinishCause::Limit => (
            "response.incomplete",
            "incomplete",
            Some(r#"{"reason":"max_output_tokens"}"#),
        ),
        FinishCause::Filter => (
            "response.incomplete",
            "incomplete",
            Some(r#"{"reason":"content_filter"}"#),
        ),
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
