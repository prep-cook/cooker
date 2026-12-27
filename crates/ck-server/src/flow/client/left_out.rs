//! The debug lines for upstream response parts a client protocol cannot carry.
use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use ck_provider::codec::event::Kind;
use ck_translate::{anthropic, chat, gemini, images};

/// The protocol, the part and the reason. All are names from the source code, so a line holds no
/// content and the set stays small.
type Loss = (&'static str, &'static str, &'static str);

/// A streamed response can lose the same part in every record, so each loss is logged once in the
/// life of the process.
static LOGGED: Mutex<BTreeSet<Loss>> = Mutex::new(BTreeSet::new());

fn log(protocol: &'static str, part: &'static str, reason: &'static str) {
    if tracing::enabled!(tracing::Level::DEBUG)
        && LOGGED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((protocol, part, reason))
    {
        tracing::debug!(protocol, part, reason, "response part left out");
    }
}

fn name(kind: Kind) -> &'static str {
    kind.name().unwrap_or("chunk")
}

pub(super) fn chat(lost: chat::egress::Diagnostic) {
    log(lost.destination, name(lost.kind), lost.reason);
}

pub(super) fn anthropic(lost: anthropic::egress::Diagnostic) {
    log(lost.destination, name(lost.kind), lost.reason);
}

pub(super) fn gemini(lost: gemini::egress::Diagnostic) {
    let part = match lost {
        gemini::egress::Diagnostic::UnsupportedEvent(kind) => name(kind),
        gemini::egress::Diagnostic::SseMetadata => "SSE metadata",
    };
    log("gemini", part, "no native carrier");
}

pub(super) fn responses(part: &'static str, _index: u64) {
    log("responses", part, "no native carrier");
}

pub(super) fn images(lost: images::Dropped) {
    log("images", lost.subject, lost.reason);
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;

    use super::*;

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn each_loss_is_logged_once_and_without_its_position() {
        use crate::flow::local_id;
        use ck_provider::codec::event::{Direction, Identity};
        use ck_provider::codec::{self, BodyMode, Operation, ResponseEgress, ResponseIngress};

        let dir = tempfile::tempdir().unwrap();
        let store = ck_stream::Store::open(ck_stream::Config::new(dir.path().join("pool"))).unwrap();
        let mut writer = store.create().unwrap();
        let mut handle = writer.allocator();
        let mut reader = store.egress_reader(writer.id(), 0).unwrap();
        let identity = Identity {
            request_id: local_id(),
            stream_id: local_id(),
            attempt: 1,
            direction: Direction::Response,
        };
        let op = Operation::Generate;
        let mode = BodyMode::Buffered;
        let mut ingress =
            codec::chat::response::Ingress::new(&mut writer, &store, identity, op, mode, 1 << 20).unwrap();
        let body = br#"{"choices":[
            {"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"},
            {"index":41,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"},
            {"index":42,"message":{"role":"assistant","content":"second"},"finish_reason":"stop"}
        ]}"#;
        ingress.advance(&mut writer, body).unwrap();
        ingress.finish(&mut writer).unwrap();
        writer.finish(ck_stream::Terminal::Done);
        let mut egress = super::super::responses_egress(&mut handle, local_id(), op, mode).unwrap();
        let lines = Lines::default();
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        while let Some(ck_stream::Read::Record(lease)) = reader.next().await {
            egress.advance(&mut handle, lease, |_| Ok(())).unwrap();
        }
        egress.finish().unwrap();
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains(r#"protocol="responses" part="choice""#), "{text}");
        assert!(!text.contains("41") && !text.contains("42"), "{text}");
    }
}
