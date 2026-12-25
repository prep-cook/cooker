//! Pending sign-ins: their state, lifetime and the callback they wait for.

use ck_config::gostr::GoStr;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::{COMPLETED_TTL, Delivery, SESSION_TTL};

#[derive(Clone)]
pub(super) struct Session {
    pub(super) identity: Arc<()>,
    /// What the API names the sign-in by. Paths are logged, so it is never the state.
    id: String,
    pub(super) provider: String,
    pub(super) status: String,
    pub(super) completed: bool,
    pub(super) expires: Instant,
    callback: Option<Callback>,
    /// The provider's answer was accepted; another one never replaces it. A binding's
    /// exchange starts with it.
    answered: bool,
    /// A v8 Sign in with ChatGPT binding (Go `oauthSession.SIWC`).
    siwc: Option<Arc<super::siwc::Flow>>,
    /// Go `SIWCCommitting`, for every sign-in: its credential may be stored from here on, so
    /// it is past cancelling and outlives its expiry until it is completed or failed.
    committing: bool,
}

impl Session {
    fn pending(provider: &str, ttl: Duration, siwc: Option<Arc<super::siwc::Flow>>) -> Self {
        Self {
            identity: Arc::new(()),
            id: uuid::Uuid::new_v4().to_string(),
            provider: provider.to_owned(),
            status: String::new(),
            completed: false,
            expires: Instant::now() + ttl,
            callback: None,
            answered: false,
            siwc,
            committing: false,
        }
    }
}

#[derive(Clone)]
pub(super) struct Callback {
    pub(super) code: String,
    pub(super) state: String,
    pub(super) error: String,
}

/// Go `oauthSessionStore`.
#[derive(Default)]
pub(crate) struct Sessions {
    pub(super) map: Mutex<HashMap<String, Session>>,
    /// The sign-in saves that have started; each takes its token under `map`'s lock.
    pub(super) saves: TaskTracker,
}

impl Sessions {
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        map.retain(|_, s| {
            let keep = s.expires > now || s.committing;
            if let Some(flow) = s.siwc.as_ref().filter(|_| !keep) {
                flow.cancel();
            }
            keep
        });
        map
    }

    /// Keeps a new pending sign-in under its state and returns its id.
    pub(super) fn register(&self, state: &str, provider: &str) -> String {
        let session = Session::pending(provider, SESSION_TTL, None);
        let id = session.id.clone();
        self.lock().insert(state.to_owned(), session);
        id
    }

    /// The state of the sign-in `id`.
    pub(in super::super) fn state_of(&self, id: &str) -> Option<String> {
        let map = self.lock();
        map.iter().find(|(_, s)| s.id == id).map(|(state, _)| state.clone())
    }

    /// The id of the sign-in with this state, for a log line.
    pub(in super::super) fn id_of(&self, state: &str) -> String {
        self.lock().get(state).map(|s| s.id.clone()).unwrap_or_default()
    }

    /// [`Self::register`] under a fixed id.
    #[cfg(test)]
    pub(in super::super) fn register_as(&self, state: &str, provider: &str, id: &str) {
        self.register(state, provider);
        self.lock().get_mut(state).unwrap().id = id.to_owned();
    }

    /// Go `GetOAuthSessionDetails`: `(provider, status, completed)`.
    pub(in super::super) fn details(&self, state: &str) -> Option<(String, String, bool)> {
        self.lock()
            .get(state.trim())
            .map(|s| (s.provider.clone(), s.status.clone(), s.completed))
    }

    pub(in super::super) fn set_error(&self, state: &str, message: &str) {
        let message = match message.trim() {
            "" => "Authentication failed",
            m => m,
        };
        if let Some(s) = self.lock().get_mut(state.trim()).filter(|s| !s.completed) {
            s.status = message.to_owned();
            s.committing = false;
            s.expires = Instant::now() + SESSION_TTL;
        }
    }

    pub(in super::super) fn complete(&self, state: &str) {
        if let Some(s) = self.lock().get_mut(state.trim()).filter(|s| !s.completed) {
            s.status.clear();
            s.callback = None;
            s.committing = false;
            s.completed = true;
            // Go keeps it a minute; a user who approves on the provider's tab and comes
            // back later should still read the success.
            s.expires = Instant::now() + SESSION_TTL;
        }
    }

    /// `(provider, status, completed)`.
    pub(super) fn get(&self, state: &str) -> Option<(String, String, bool)> {
        self.lock()
            .get(state.trim())
            .map(|s| (s.provider.clone(), s.status.clone(), s.completed))
    }

    pub(super) fn is_pending(&self, state: &str, provider: &str) -> bool {
        let provider = provider.trim().go_lower();
        self.lock().get(state.trim()).is_some_and(|s| {
            !s.completed && s.status.is_empty() && (provider.is_empty() || s.provider.go_eq_fold(&provider))
        })
    }

    /// The sign-in is pending and has not had its callback.
    pub(in super::super) fn waits(&self, state: &str) -> bool {
        self.lock()
            .get(state.trim())
            .is_some_and(|s| !s.completed && s.status.is_empty() && !s.answered)
    }

    /// Go `Cancel`. A sign-in whose commit has started ([`Self::claim_commit`]) is past
    /// cancelling: the commit leaves the session completed or failed, so the answer is
    /// `false` either way.
    pub(in super::super) fn cancel(&self, state: &str) -> bool {
        let mut map = self.lock();
        let state = state.trim();
        if map
            .get(state)
            .is_some_and(|s| !s.completed && s.status.is_empty() && !s.committing)
        {
            if let Some(flow) = map.remove(state).and_then(|s| s.siwc) {
                flow.cancel();
            }
            return true;
        }
        false
    }

    /// Go `WriteOAuthCallbackFileForPendingSession`: keeps the callback for the waiter.
    /// A binding's state is refused: its code may only reach the API's callback.
    pub(super) fn deliver(&self, provider: &str, state: &str, code: &str, error: &str) -> Delivery {
        let Some(provider) = normalize_callback_provider(provider) else {
            return Delivery::NotPending;
        };
        if !valid_state(state) {
            return Delivery::NotPending;
        }
        let mut map = self.lock();
        let Some(s) = map.get_mut(state.trim()) else {
            return Delivery::NotPending;
        };
        if s.siwc.is_some() {
            return Delivery::RequiresV8;
        }
        if s.completed || !s.status.is_empty() || !s.provider.go_eq_fold(&provider) {
            return Delivery::NotPending;
        }
        if s.answered {
            return Delivery::Answered;
        }
        s.answered = true;
        s.callback = Some(Callback {
            code: code.trim().to_owned(),
            state: state.trim().to_owned(),
            error: error.trim().to_owned(),
        });
        Delivery::Delivered
    }

    /// Go `registerSIWC`: the id, or `None` when the state exists or the credential
    /// already has a pending binding.
    pub(in super::super) fn register_siwc(
        &self,
        state: &str,
        flow: Arc<super::siwc::Flow>,
        ttl: Duration,
    ) -> Option<String> {
        let mut map = self.lock();
        let busy = map.values().any(|s| {
            !s.completed && s.status.is_empty() && s.siwc.as_ref().is_some_and(|f| f.target_id == flow.target_id)
        });
        if busy || map.contains_key(state) {
            return None;
        }
        let session = Session::pending("codex", ttl, Some(flow));
        let id = session.id.clone();
        map.insert(state.to_owned(), session);
        Some(id)
    }

    /// The binding a state belongs to, whatever its status.
    pub(in super::super) fn siwc(&self, state: &str) -> Option<Arc<super::siwc::Flow>> {
        self.lock().get(state.trim()).and_then(|s| s.siwc.clone())
    }

    /// Accepts the binding's one callback while it is pending.
    pub(in super::super) fn begin_siwc(&self, state: &str, flow: &Arc<super::siwc::Flow>) -> bool {
        let mut map = self.lock();
        match map.get_mut(state) {
            Some(s) if Self::siwc_pending(s, flow) && !s.answered => {
                s.answered = true;
                true
            }
            _ => false,
        }
    }

    /// The binding is still pending (not cancelled, expired, failed or completed).
    pub(in super::super) fn siwc_is_pending(&self, state: &str, flow: &Arc<super::siwc::Flow>) -> bool {
        self.lock().get(state).is_some_and(|s| Self::siwc_pending(s, flow))
    }

    /// The point of a sign-in after which its credential may be stored, where it is pending
    /// and `fits`: [`Self::cancel`] came before it, or answers `false`. The token makes
    /// [`Self::end_pending`] wait for the commit.
    pub(super) fn claim_commit(
        &self,
        state: &str,
        fits: impl FnOnce(&Session) -> bool,
    ) -> Option<(Arc<()>, TaskTrackerToken)> {
        let mut map = self.lock();
        let s = map
            .get_mut(state)
            .filter(|s| !s.completed && s.status.is_empty() && fits(s))?;
        s.committing = true;
        Some((s.identity.clone(), self.saves.token()))
    }

    /// Go `claimSIWCCommit`; callers hold `disk`, so file mutations are fenced. A commit
    /// that had to wait for the file's lock claims again: its tokens are stored already.
    pub(in super::super) fn claim_siwc_commit(
        &self,
        state: &str,
        flow: &Arc<super::siwc::Flow>,
    ) -> Option<TaskTrackerToken> {
        let claimed = self.claim_commit(state, |s| Self::siwc_pending(s, flow));
        claimed.map(|(_, saving)| saving)
    }

    /// Shutdown's last step for sign-ins: the pending ones end, so a late answer saves
    /// nothing, and the saves already started are waited for. A save takes its token
    /// under the sessions lock, so each sign-in is one or the other.
    pub(in super::super) async fn end_pending(&self) {
        self.lock().retain(|_, s| s.completed || !s.status.is_empty());
        self.saves.close();
        self.saves.wait().await;
    }

    fn siwc_pending(s: &Session, flow: &Arc<super::siwc::Flow>) -> bool {
        !s.completed && s.status.is_empty() && s.siwc.as_ref().is_some_and(|f| Arc::ptr_eq(f, flow))
    }

    /// Go `beginSIWCFileMutation` (callers hold `disk`): a v8 upload or delete of a
    /// binding's file, even an identical one, fails that binding.
    pub(in super::super) fn invalidate_siwc(&self, path: &std::path::Path) {
        let mut map = self.lock();
        for s in map.values_mut() {
            if let Some(flow) = s.siwc.as_ref()
                && !s.completed
                && s.status.is_empty()
                && super::siwc::same_path(path, &flow.path)
            {
                flow.cancel();
                s.status = "SIWC binding target changed; start a new binding".into();
                s.committing = false;
                s.expires = Instant::now() + COMPLETED_TTL;
            }
        }
    }

    pub(super) fn take_callback(&self, state: &str) -> Option<Callback> {
        self.lock().get_mut(state).and_then(|s| s.callback.take())
    }
}

/// Go `ValidateOAuthState`.
pub(super) fn valid_state(state: &str) -> bool {
    let s = state.trim();
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Go `NormalizeOAuthCallbackProvider`: the built-in aliases, else the lowercased
/// name when it holds only letters, digits and hyphens.
pub(crate) fn normalize_callback_provider(provider: &str) -> Option<String> {
    let p = provider.trim().go_lower();
    let builtin = match p.as_str() {
        "anthropic" | "claude" => Some("anthropic"),
        "codex" | "openai" => Some("codex"),
        "antigravity" | "anti-gravity" => Some("antigravity"),
        "xai" | "x-ai" | "x.ai" | "grok" => Some("xai"),
        "devin" | "cognition" => Some("devin"),
        "meta" | "muse" => Some("meta"),
        _ => None,
    };
    if let Some(b) = builtin {
        return Some(b.to_owned());
    }
    (!p.is_empty()
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    .then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_and_providers_follow_go() {
        assert!(valid_state("kmi-ai-1759.x_y"));
        for bad in ["", "a/b", "a\\b", "a..b", "sp ace", &"x".repeat(129)] {
            assert!(!valid_state(bad), "{bad}");
        }
        assert_eq!(normalize_callback_provider(" Claude ").as_deref(), Some("anthropic"));
        assert_eq!(normalize_callback_provider("grok").as_deref(), Some("xai"));
        assert_eq!(normalize_callback_provider("kimi").as_deref(), Some("kimi"));
        assert_eq!(normalize_callback_provider("kimi_ai"), None);
    }

    #[test]
    fn sessions_follow_go_lifecycle() {
        let s = Sessions::default();
        s.register("st", "codex");
        assert!(s.is_pending("st", "CODEX"));
        assert_eq!(s.deliver("openai", "st", "c", ""), Delivery::Delivered);
        assert_eq!(s.deliver("codex", "st", "late", ""), Delivery::Answered);
        assert_eq!(s.take_callback("st").map(|c| c.code).as_deref(), Some("c"));
        assert_eq!(s.deliver("codex", "st", "late", ""), Delivery::Answered);
        assert!(s.take_callback("st").is_none(), "a sign-in takes one answer");
        s.set_error("st", " ");
        assert_eq!(
            s.get("st"),
            Some(("codex".into(), "Authentication failed".into(), false))
        );
        assert!(!s.cancel("st"), "an errored session is not cancellable");
        assert_eq!(s.deliver("codex", "st", "c", ""), Delivery::NotPending);
        s.register("done", "meta");
        s.complete("done");
        assert_eq!(s.get("done"), Some(("meta".into(), String::new(), true)));
        assert!(!s.cancel("done"));
        // 61 s later the success still reads, and a second callback is still refused.
        s.lock().get_mut("done").unwrap().expires -= Duration::from_secs(61);
        assert_eq!(s.get("done"), Some(("meta".into(), String::new(), true)));
        assert_eq!(s.deliver("meta", "done", "c", ""), Delivery::NotPending);
        s.register("live", "kimi");
        assert!(s.cancel("live"));
        assert!(s.get("live").is_none());
    }

    /// Go `TestSIWCBindCommitSurvivesSessionExpiry`: a binding whose disk commit has
    /// started outlives its session expiry so it can report the outcome, and completing
    /// it releases that hold.
    #[test]
    fn a_claimed_siwc_commit_outlives_the_session_expiry() {
        let s = Sessions::default();
        let flow = super::super::siwc::Flow::idle("codex.json");
        assert!(s.register_siwc("st", flow.clone(), Duration::from_secs(300)).is_some());
        assert!(s.claim_siwc_commit("st", &flow).is_some());
        let expire = || s.lock().get_mut("st").unwrap().expires = Instant::now();
        expire();
        assert_eq!(s.get("st"), Some(("codex".into(), String::new(), false)));
        assert!(!s.cancel("st"), "a started commit is past cancelling");
        s.complete("st");
        assert_eq!(s.get("st"), Some(("codex".into(), String::new(), true)));
        expire();
        assert!(s.get("st").is_none(), "the completed session no longer holds on");
    }
}
