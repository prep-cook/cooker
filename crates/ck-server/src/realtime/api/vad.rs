//! Keep speech detection and interruption, but only an admitted `response.create` may
//! start a reply. The provider otherwise replies by default, even without an update.

use std::sync::{Arc, Mutex, PoisonError};

use ck_provider::exec_session::Frame;
use ck_provider::json;

const DETECTION: &str = "session.audio.input.turn_detection";
const PATHS: [&str; 2] = [DETECTION, "session.turn_detection"];
const MANUAL: &[u8] = br#"{"type":"server_vad","create_response":false}"#;

/// Either transport can change detection. Keep just that field, not the whole session.
#[derive(Clone, Default)]
pub(super) struct Detection(Arc<Mutex<Option<Setting>>>);

struct Setting {
    path: &'static str,
    value: Vec<u8>,
}

impl Detection {
    fn remember(&self, body: &[u8]) -> bool {
        for path in PATHS {
            let field = json::get(body, path);
            if field.exists() {
                *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Setting {
                    path,
                    value: field.raw().to_vec(),
                });
                return true;
            }
        }
        false
    }

    /// A call offer or the initial socket update, after applying the client secret.
    pub fn configure(&self, body: &mut Vec<u8>, limited: bool) {
        let present = self.remember(body);
        if !limited {
            return;
        }
        if !json::get(body, "session.type").exists() {
            json::set_str(body, "session.type", "realtime");
        }
        if !present {
            json::set_raw(body, DETECTION, MANUAL);
        }
        restrict(body);
    }

    /// Explicit null means push-to-talk. No update is needed to prevent automatic replies.
    pub fn update(&self) -> Option<Frame> {
        let setting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut event = br#"{"type":"session.update","session":{"type":"realtime"}}"#.to_vec();
        match setting.as_ref() {
            Some(field) if field.value == b"null" => return None,
            Some(field) => {
                json::set_raw(&mut event, field.path, &field.value);
                restrict(&mut event);
            }
            None => {
                json::set_raw(&mut event, DETECTION, MANUAL);
            }
        }
        Some(Frame::Text(event.into()))
    }

    pub fn guard(&self, frame: Frame, limited: impl FnOnce() -> bool) -> Frame {
        if let Frame::Text(text) = &frame
            && json::get(text, "type").str() == "session.update"
            && self.remember(text)
            && limited()
        {
            let mut update = text.to_vec();
            restrict(&mut update);
            return Frame::Text(update.into());
        }
        frame
    }
}

fn restrict(body: &mut Vec<u8>) {
    for path in PATHS {
        if json::get(body, path).is_object() {
            json::set_bool(body, &format!("{path}.create_response"), false);
            // A server idle timeout also asks for a response.
            if json::get(body, &format!("{path}.idle_timeout_ms")).exists() {
                json::set_raw(body, &format!("{path}.idle_timeout_ms"), b"null");
            }
        }
    }
}
