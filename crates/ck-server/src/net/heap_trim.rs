//! Source: crates/cooker/src/main.rs@546ca49d (heap_trim).
//! Source: crates/ck-wire/src/idle.rs@546ca49d (activity and park).
//! Return freed glibc heap pages after startup, during sustained work, and when work stops.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};

const TICK: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(50);
const MAX_GAP: u32 = 12;

fn cpu_time() -> Duration {
    // SAFETY: getrusage writes only into the struct it is given.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(usage.ru_utime) + tv(usage.ru_stime)
}

pub async fn run() {
    loop {
        let (mut last, mut ticks) = (cpu_time(), 0);
        loop {
            tokio::time::sleep(TICK).await;
            let now = cpu_time();
            let quiet = now.saturating_sub(last) < QUIET;
            last = now;
            ticks += 1;
            if quiet || ticks >= MAX_GAP {
                // Milliseconds to tens of ms on a large heap: not on a request thread.
                // SAFETY: malloc_trim only releases the allocator's own free memory.
                let _ = tokio::task::spawn_blocking(|| unsafe { libc::malloc_trim(0) }).await;
                ticks = 0;
            }
            if quiet {
                break;
            }
        }
        park().await;
    }
}

/// Wakes the parked task when a response body is done (sent, or dropped with the
/// connection).
pub fn layer(app: axum::Router) -> axum::Router {
    app.layer(tower::util::MapResponseLayer::new(|res: axum::response::Response| {
        res.map(|body| Body::new(Done(body)))
    }))
}

struct Done(Body);

impl HttpBody for Done {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.get_mut().0).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.0.size_hint()
    }
}

impl Drop for Done {
    fn drop(&mut self) {
        activity();
    }
}

use std::sync::atomic::{AtomicBool, Ordering};

static PARKED: AtomicBool = AtomicBool::new(false);
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Wakes a parked task, if one is parked.
pub(crate) fn activity() {
    if PARKED.load(Ordering::Relaxed) && PARKED.swap(false, Ordering::AcqRel) {
        WAKE.notify_one();
    }
}

/// Waits for the next [`activity`]. An activity between marking the task parked and
/// awaiting is kept: `notify_one` stores a permit.
async fn park() {
    PARKED.store(true, Ordering::Release);
    WAKE.notified().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn activity_wakes_a_parked_task_once() {
        // Nothing parked: no permit is stored.
        activity();
        let parked = tokio::spawn(park());
        tokio::task::yield_now().await;
        assert!(!parked.is_finished(), "woke without activity");
        while !PARKED.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        activity();
        tokio::time::timeout(std::time::Duration::from_secs(1), parked)
            .await
            .expect("activity wakes the parked task")
            .unwrap();
    }
}
