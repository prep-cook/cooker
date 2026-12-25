//! The callback of a binding and the token exchange it starts.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, PoisonError};

use ck_provider::codex_siwc::REDIRECT_URI;

use super::auth_files::Query;
use super::commit::{commit, fail_session};
use super::{CallbackRequest, Management, Refused};

/// The scheme, host and path of an already-parsed callback URL, as Go compares them,
/// or `None` when it carries user info.
fn callback_target(raw: &str) -> Option<(String, String, String)> {
    // Go `URL.Path`: escapes decoded (Go's parser has rejected bad ones), `+`, `&` and
    // `;` literal, nothing normalized.
    let parsed = ck_config::go_url::parse(raw)?;
    let before_query = raw.split('#').next()?.split('?').next()?;
    let (_, rest) = before_query.split_once("://")?;
    let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    if authority.contains('@') {
        return None;
    }
    let path = crate::http::percent_decode(path);
    let host = parsed.host().to_owned();
    Some((parsed.scheme, host, path))
}

/// Go `handleOAuthCallbackV8` for a binding's state; `None` hands any other state to
/// the ordinary callback. `query` is the GET query, whose keys may not repeat.
pub(in super::super) fn callback(
    state: &Arc<Management>,
    req: &CallbackRequest,
    query: Option<&Query>,
) -> Option<Result<(), Refused>> {
    let invalid = |message| Some(Err(Refused::Invalid(message)));
    let two_answers = || Some(Err(Refused::Unknown));
    let mut sid = req.state.trim().to_owned();
    let redirect_raw = req.redirect_url.trim();
    let mut redirect = None;
    if !redirect_raw.is_empty() {
        if ck_config::go_url::parse(redirect_raw).is_none() {
            return invalid("invalid redirect_url");
        }
        let q = Query::parse(Some(
            redirect_raw
                .split('#')
                .next()
                .and_then(|u| u.split_once('?'))
                .map(|(_, q)| q.to_owned())
                .unwrap_or_default(),
        ));
        if !super::oauth::agree(&mut sid, q.first("state")) {
            return two_answers();
        }
        redirect = Some(q);
    }
    // One that has ended or has its answer is refused as any other state is.
    let flow = state.oauth.siwc(&sid).filter(|_| state.oauth.waits(&sid))?;
    let (mut code, mut client_id, mut error) = (
        req.code.trim().to_owned(),
        req.client_id.trim().to_owned(),
        req.error.trim().to_owned(),
    );
    if let Some(q) = &redirect
        && !(super::oauth::agree(&mut code, q.first("code"))
            && super::oauth::agree(&mut client_id, q.first("client_id"))
            && super::oauth::agree(&mut error, q.first("error")))
    {
        return two_answers();
    }
    let conflicting = || invalid("conflicting callback parameters");
    if let Some(q) = query
        && ["provider", "state", "code", "client_id", "error"]
            .iter()
            .any(|k| q.all(k).len() > 1)
    {
        return conflicting();
    }
    let provider = req.provider.trim();
    if !provider.is_empty() && super::oauth::normalize_callback_provider(provider).as_deref() != Some("codex") {
        return invalid("provider does not match state");
    }
    if let Some(q) = &redirect {
        let expected = Some((
            "http".to_owned(),
            "127.0.0.1:1455".to_owned(),
            "/auth/callback".to_owned(),
        ));
        let fragment = redirect_raw.split_once('#').is_some_and(|(_, f)| !f.is_empty());
        if fragment || callback_target(redirect_raw) != expected {
            return invalid("unexpected SIWC callback URL");
        }
        if ["state", "code", "client_id", "error"]
            .iter()
            .any(|k| q.all(k).len() > 1)
        {
            return conflicting();
        }
    }
    if error.is_empty() && (code.is_empty() || client_id.is_empty()) {
        return invalid("SIWC callback requires code and client_id");
    }
    if !state.oauth.begin_siwc(&sid, &flow) {
        return Some(Err(Refused::Ended(
            "SIWC session is no longer accepting callbacks".into(),
        )));
    }
    if !error.is_empty() {
        // Never the provider's text, which can quote what it was sent.
        fail_session(state, &sid, &flow, "SIWC authorization was denied or failed");
        return Some(Ok(()));
    }
    let (worker, task_flow) = (state.clone(), flow.clone());
    let (guard, guard_sid, guard_flow) = (state.clone(), sid.clone(), flow.clone());
    // Logged in place of the state, which is a secret.
    let id = state.oauth.id_of(&sid);
    let commit_id = id.clone();
    let work = async move {
        if !super::oauth::admit_grant_work(&worker).await {
            return fail_session(&worker, &sid, &task_flow, "credential recovery required");
        }
        if !worker.oauth.siwc_is_pending(&sid, &task_flow) {
            return;
        }
        let oauth = match &worker.login_base {
            Some(base) => ck_provider::codex_oauth::CodexOAuth::new(super::oauth::login_client(&worker))
                .with_siwc_token_url(&format!("{base}/api/accounts/oauth/token")),
            None => ck_provider::codex_oauth::CodexOAuth::new(super::oauth::login_client(&worker)),
        };
        let exchange = oauth.exchange_siwc(
            &code,
            &client_id,
            REDIRECT_URI,
            &task_flow.device_id,
            &task_flow.verifier,
        );
        // Past the deadline the session has expired: nothing to report.
        let Ok(tokens) = tokio::time::timeout_at(task_flow.deadline.into(), exchange).await else {
            return;
        };
        // The credential's preparation lock, which every outer token refresh holds from
        // its read to its commit: the binding lands before or after a refresh, so it
        // never makes a rotated outer token stale (Go keeps both through its mutation
        // gate). Owned and moved into the commit, so a cancel that aborts this task while
        // the commit runs does not release it.
        let lock = worker.rt.store().prepare_lock(&task_flow.target_id);
        let Ok(prepared) = tokio::time::timeout_at(task_flow.deadline.into(), lock.lock_owned()).await else {
            return;
        };
        let tokens = tokens.ok();
        let (waiting_sid, waiting_flow) = (sid.clone(), task_flow.clone());
        let ended = super::auth_files::with_codex_lock(&worker, move |state, lock| {
            let _prepared = &prepared;
            // The commit runs on a blocking thread, outside the worker's panic catch.
            let committed = catch_unwind(AssertUnwindSafe(|| {
                commit(state, &sid, &task_flow, tokens.as_ref(), lock)
            }));
            committed.unwrap_or_else(|_| {
                tracing::error!("codex SIWC commit panicked; sign-in {commit_id} failed");
                fail_session(state, &sid, &task_flow, super::oauth::PANIC_MESSAGE);
                Ok(())
            })
        })
        .await;
        // The wait for the file's lock failed; a claimed commit would keep the session.
        if ended.is_err() {
            let message = "Failed to save SIWC binding; the target may have changed";
            fail_session(&worker, &waiting_sid, &waiting_flow, message);
        }
    };
    let task = state.work.spawn(async move {
        if super::oauth::panicked(&id, "codex SIWC", work).await {
            fail_session(&guard, &guard_sid, &guard_flow, super::oauth::PANIC_MESSAGE);
        }
    });
    *flow.exchange.lock().unwrap_or_else(PoisonError::into_inner) = Some(task.abort_handle());
    Some(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, started_state};
    use super::super::{bind, shutdown_tests::token_endpoint};
    use super::*;
    use std::time::Duration;

    /// A cancel that aborts the exchange task while its commit runs leaves the commit
    /// holding the preparation lock: an outer refresh cannot read the credential until
    /// the commit returns, so the binding never makes its rotated tokens stale.
    ///
    /// Single-threaded: the exchange task acquires the lock and spawns its commit in one
    /// poll, so once the test sees the lock taken the commit is running (on the blocking
    /// pool, paused on `disk`).
    #[tokio::test]
    async fn a_cancelled_binding_holds_the_preparation_lock_through_its_commit() {
        let base = token_endpoint().await;
        let (dir, _file, state) = fixture(Some(base));
        let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
        // Hold `disk` so the commit pauses at its start, holding the preparation lock.
        let (held_tx, held) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let state = state.clone();
            move || {
                let _disk = state.disk.lock().unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }
        });
        held.recv().unwrap();
        let req = CallbackRequest {
            state: sid.clone(),
            code: "c".into(),
            client_id: "oaiapp_issued".into(),
            ..Default::default()
        };
        assert_eq!(callback(&state, &req, None).unwrap(), Ok(()));
        let lock = state.rt.store().prepare_lock("codex.json");
        tokio::time::timeout(Duration::from_secs(5), async {
            while lock.try_lock().is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the commit takes the preparation lock");
        let flow = state.oauth.siwc(&sid).unwrap();
        let task = flow.exchange.lock().unwrap().clone().unwrap();
        flow.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !task.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the cancel aborts the exchange task");
        assert!(
            lock.try_lock().is_err(),
            "the paused commit still holds the preparation lock"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
        tokio::time::timeout(Duration::from_secs(5), lock.lock_owned())
            .await
            .expect("released once the commit returns");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
