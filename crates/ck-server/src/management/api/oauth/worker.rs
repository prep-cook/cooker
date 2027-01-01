//! A sign-in's background worker and what it waits on.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
// The runtime's clock, which a test can pause.
use tokio::time::Instant;

use super::sessions::Callback;
use super::{CALLBACK_WAIT, Management, fail_session, stop_forwarder};

/// The session error after a login worker panicked.
pub(in super::super) const PANIC_MESSAGE: &str =
    "Sign-in failed because of an internal error. Start the sign-in again.";

/// Awaits a login worker, catching a panic in it, including one a blocking save task
/// passed on ([`resume_panic`]). Its error line names only the provider and the sign-in's id
/// (a panic payload can quote tokens, and the state is a secret). Returns whether it panicked. Go recovers nothing in
/// these goroutines, so there a panic ends the process.
pub(in super::super) async fn panicked(id: &str, provider: &str, work: impl Future<Output = ()>) -> bool {
    let caught = AssertUnwindSafe(work).catch_unwind().await.is_err();
    if caught {
        tracing::error!("{provider} sign-in worker panicked; sign-in {id} failed");
    }
    caught
}

/// Spawns a login's worker: a panic fails the session ([`PANIC_MESSAGE`]) instead of
/// leaving it waiting until [`SESSION_TTL`], and the login's callback forwarder
/// (`(port, id)`) stops however the worker ends.
pub(super) fn spawn_login(
    state: &Arc<Management>,
    sid: &str,
    provider: &'static str,
    forwarder: Option<(u16, u64)>,
    work: impl Future<Output = ()> + Send + 'static,
) {
    let (worker, sid) = (state.clone(), sid.to_owned());
    state.work.spawn(async move {
        let id = worker.oauth.id_of(&sid);
        if panicked(&id, provider, work).await {
            fail_session(&worker, &sid, PANIC_MESSAGE);
        }
        if let Some((port, id)) = forwarder {
            stop_forwarder(&worker, port, id);
        }
    });
}

/// Go's callback wait: every 500 ms for up to five minutes, until the callback
/// arrives, the session stops being pending, or the deadline passes (recorded as the
/// session's error).
pub(super) async fn next_callback(state: &Management, sid: &str, provider: &str) -> Option<Callback> {
    let deadline = Instant::now() + CALLBACK_WAIT;
    loop {
        if !state.oauth.is_pending(sid, provider) {
            return None;
        }
        if Instant::now() > deadline {
            let message = if provider == "antigravity" {
                "OAuth flow timed out"
            } else {
                "Timeout waiting for OAuth callback"
            };
            state.oauth.set_error(sid, message);
            return None;
        }
        if let Some(cb) = state.oauth.take_callback(sid) {
            return Some(cb);
        }
        tokio::select! {
            biased;
            () = state.stopping.cancelled() => {
                state.oauth.set_error(sid, "Sign-in cancelled because the service is shutting down");
                return None;
            },
            () = tokio::time::sleep(Duration::from_millis(500)) => {},
        }
    }
}

/// [`next_callback`] with the Claude and Codex checks: an error first, then the state.
/// Returns the code.
pub(super) async fn wait_for_callback(
    state: &Management,
    sid: &str,
    provider: &str,
    bad_request: &str,
) -> Option<String> {
    let cb = next_callback(state, sid, provider).await?;
    if !cb.error.is_empty() {
        state.oauth.set_error(sid, bad_request);
        return None;
    }
    if cb.state != sid {
        state.oauth.set_error(sid, "State code error");
        return None;
    }
    Some(cb.code)
}

/// Go `watchOAuthSessionCancel`: resolves once the session stops being pending.
pub(super) async fn cancelled(state: &Management, sid: &str, provider: &str) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !state.oauth.is_pending(sid, provider) {
            return;
        }
    }
}
