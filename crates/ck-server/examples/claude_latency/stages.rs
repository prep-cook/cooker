//! The proxy's internal marks: `cpa_latency` trace events from the Claude executor. Of
//! its three, only `prepared` is on the path the served `/v1/messages` takes.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub static MARKS: Mutex<Vec<(&'static str, Instant)>> = Mutex::new(Vec::new());
/// Marks are recorded only while a one-client run collects them; concurrent runs would
/// interleave requests in one vector.
pub static COLLECTING: AtomicBool = AtomicBool::new(false);
pub const STAGES: [&str; 1] = ["prepared"];
/// The spans between neighbouring points of one request: the client start, the proxy's
/// marks, the mock's timestamps (request head, whole body) and the client's first byte.
pub const STAGE_KEYS: [&str; 4] = [
    "start->prepared",
    "prepared->upstream_head",
    "upstream_head->upstream_done",
    "upstream_done->client_first",
];

pub struct Probe;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Probe {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Stage(Option<&'static str>);
        impl tracing::field::Visit for Stage {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "stage" {
                    self.0 = STAGES.iter().copied().find(|s| *s == value);
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        if !COLLECTING.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let mut stage = Stage(None);
        event.record(&mut stage);
        if let Some(stage) = stage.0 {
            MARKS.lock().unwrap().push((stage, now));
        }
    }
}
