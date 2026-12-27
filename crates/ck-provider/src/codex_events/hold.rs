//! Codex stream bootstrap buffering (`codex.stream-bootstrap-buffering`): the events that show
//! the client nothing yet wait here, so an early rejection can move to another credential.

use crate::rawjson;
use std::time::{Duration, Instant};

use super::Events;
use crate::codex_response::{BOOTSTRAP_MAX_BYTES, BOOTSTRAP_MAX_FRAMES, INCOMPLETE_MESSAGE, bufferable};
use crate::exec::{ExecError, FailureScope};

/// What the held events have spent, and the usage they reported.
pub(super) struct Hold {
    lines: usize,
    bytes: usize,
    until: Option<Instant>,
    usage: Option<String>,
}

impl Events {
    /// Holds the events before the first content, until `timeout` when there is one.
    pub(crate) fn holding(mut self, timeout: Option<Duration>) -> Self {
        self.hold = Some(Hold {
            lines: 0,
            bytes: 0,
            until: timeout.and_then(|timeout| Instant::now().checked_add(timeout)),
            usage: None,
        });
        self
    }

    /// A body that ended before its completion. While events are held the client saw nothing, so
    /// another credential may answer.
    pub(super) fn incomplete(&self) -> ExecError {
        if self.hold.as_ref().is_some_and(|hold| hold.lines > 0) {
            return ExecError::local(408, FailureScope::Transport, INCOMPLETE_MESSAGE);
        }
        self.backend.incomplete()
    }

    /// Counts one upstream line. Past a limit the held events go out.
    pub(super) fn spend(&mut self, raw: &[u8]) {
        if let Some(hold) = &mut self.hold {
            hold.lines += 1;
            hold.bytes += raw.len();
            if hold.lines > BOOTSTRAP_MAX_FRAMES
                || hold.bytes > BOOTSTRAP_MAX_BYTES
                || hold.until.is_some_and(|until| Instant::now() >= until)
            {
                self.hold = None;
            }
        }
    }

    /// Keeps the hold for a payload without content; any other releases what is held.
    pub(super) fn show(&mut self, kind: &str, payload: &str) {
        let Some(hold) = &mut self.hold else { return };
        if kind != "response.metadata" && !bufferable(kind, payload) {
            self.hold = None;
            return;
        }
        let usage = rawjson::get(payload, "response.usage");
        if usage.kind() == rawjson::Kind::Object {
            hold.usage = Some(usage.json().to_owned());
        }
    }

    /// Queues the `response.failed` that ends a failed body, in place of any held events.
    pub(super) fn failed(&mut self, event: Option<String>) {
        if let Some(event) = self.reject(event) {
            self.text(b"data: ");
            self.text(event.as_bytes());
            self.text(b"\n\n");
        }
    }

    /// Drops the held events of a failed body. The error the caller reports ends the attempt; a
    /// `response.failed` goes with it only to carry usage the upstream reported.
    fn reject(&mut self, failed: Option<String>) -> Option<String> {
        let Some(hold) = self.hold.take() else { return failed };
        self.out.clear();
        let failed =
            failed.unwrap_or_else(|| r#"{"type":"response.failed","response":{"status":"failed"}}"#.to_owned());
        if rawjson::get(&failed, "response.usage").kind() == rawjson::Kind::Object {
            return Some(failed);
        }
        if let Some(usage) = hold.usage {
            return Some(crate::codex_json::set_raw(&failed, "response.usage", &usage));
        }
        let tool = rawjson::get(&failed, "response.tool_usage.image_gen");
        ["total_tokens", "input_tokens", "output_tokens"]
            .iter()
            .any(|count| tool.get(count).i64() > 0)
            .then_some(failed)
    }
}
