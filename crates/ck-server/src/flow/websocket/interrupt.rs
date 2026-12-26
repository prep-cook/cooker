//! A client's `response.interrupt`: it ends the turn that runs on the socket, which stays open.

use std::sync::{Mutex, MutexGuard, PoisonError};

use ck_data_control::continuation::ResponseId;
use ck_provider::json;
use tokio_util::sync::CancellationToken;

/// The response a client may interrupt: the one it knows the ID of and got no end of.
#[derive(Default)]
pub(super) struct Running(Mutex<Option<Open>>);

struct Open {
    id: ResponseId,
    interrupted: CancellationToken,
}

impl Running {
    fn lock(&self) -> MutexGuard<'_, Option<Open>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Interrupts the running response if `frame` names it and `release` gives up its publication.
    pub(super) fn interrupt(&self, frame: &[u8], release: impl FnOnce(ResponseId) -> bool) -> bool {
        let named = response_id(json::get(frame, "response_id"));
        let running = self.lock();
        let Some(open) = running.as_ref().filter(|open| named == Some(open.id)) else {
            return false;
        };
        let released = release(open.id);
        if released {
            open.interrupted.cancel();
        }
        released
    }
}

fn response_id(value: json::Res<'_>) -> Option<ResponseId> {
    ResponseId::parse(std::str::from_utf8(&value.bytes()).ok()?)
}

/// What one turn told its client. Dropped with the turn, after which nothing can be interrupted.
pub(super) struct Reply<'a> {
    running: &'a Running,
    interrupted: CancellationToken,
    /// The members of the created response that its end repeats.
    created: Vec<u8>,
    /// The events sent, which is the next one's `sequence_number`.
    sent: i64,
}

impl<'a> Reply<'a> {
    pub(super) fn new(running: &'a Running) -> Self {
        Self {
            running,
            interrupted: CancellationToken::new(),
            created: b"{}".to_vec(),
            sent: 0,
        }
    }

    /// Notes `event`, which is sent next.
    pub(super) fn follow(&mut self, event: &str) {
        self.sent += 1;
        let event = event.as_bytes();
        match &*json::get(event, "type").bytes() {
            b"response.created" => {
                let response = json::get(event, "response");
                for name in ["id", "object", "created_at", "model", "store"] {
                    let value = response.get(name);
                    if value.exists() {
                        json::set_raw(&mut self.created, name, value.raw());
                    }
                }
                *self.running.lock() = response_id(response.get("id")).map(|id| Open {
                    id,
                    interrupted: self.interrupted.clone(),
                });
            }
            b"response.completed" | b"response.incomplete" | b"response.failed" | b"error" => {
                *self.running.lock() = None;
            }
            _ => {}
        }
    }

    /// Ends when the client interrupts the response; never once the response has ended.
    pub(super) async fn interrupted(&self) {
        if self.running.lock().is_none() {
            return std::future::pending().await;
        }
        self.interrupted.cancelled().await;
    }

    /// The event that ends the interrupted response, as the Codex upstream ends one. Its usage is
    /// not known yet.
    pub(super) fn ending(&self) -> String {
        let mut response = self.created.clone();
        json::set_str(&mut response, "status", "incomplete");
        json::set_raw(&mut response, "error", "null");
        json::set_raw(&mut response, "incomplete_details", r#"{"reason":"interrupted"}"#);
        json::set_raw(&mut response, "output", "[]");
        json::set_raw(&mut response, "usage", "null");
        let mut event = br#"{"type":"response.incomplete"}"#.to_vec();
        json::set_int(&mut event, "sequence_number", self.sent);
        json::set_raw(&mut event, "response", response);
        String::from_utf8_lossy(&event).into_owned()
    }
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        *self.running.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    /// The producer may have ended and published the turn while its client still reads the answer.
    #[test]
    fn only_a_running_turn_that_is_not_published_is_interrupted() {
        let running = Running::default();
        let mut reply = Reply::new(&running);
        let (id, other) = (ResponseId::random(), ResponseId::random());
        let frame = |id: ResponseId| format!(r#"{{"type":"response.interrupt","response_id":"{}"}}"#, id.text());
        let ask = |named, released| {
            running.interrupt(frame(named).as_bytes(), |asked| {
                assert!(asked == id, "another turn was released");
                released
            })
        };
        assert!(!ask(id, true), "the client has no ID yet");
        reply.follow(&format!(
            r#"{{"type":"response.created","response":{{"id":"{}"}}}}"#,
            id.text()
        ));
        assert!(!ask(other, true));
        assert!(!ask(id, false), "a published turn has ended");
        assert!(reply.interrupted().now_or_never().is_none());
        assert!(ask(id, true));
        assert!(reply.interrupted().now_or_never().is_some());
        reply.follow(r#"{"type":"response.completed"}"#);
        assert!(!ask(id, true));
    }
}
