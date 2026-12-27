//! Writing an exchanged token set into the bound credential.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use ck_provider::codex_siwc::{self, Tokens};
use serde_json::{Map, Value};

use super::auth_files::{CodexLock, jwt_claims, path_of};
use super::{Flow, Management, eligible, has_outer};

/// Go `siwcBindSession.fail`: the fixed message, never an upstream body.
pub(super) fn fail_session(state: &Management, sid: &str, flow: &Flow, message: &str) {
    state.oauth.set_error(sid, message);
    flow.cancel();
    settled(state, sid);
}

fn settled(state: &Management, sid: &str) {
    if let Some(settled) = &state.login_settled {
        let _ = settled.send(sid.to_owned());
    }
}

/// Go `siwcBindSession.exchange` after the token response. Holds `disk` from the
/// pending check through publication, so v8 uploads and deletes of the file land
/// before (failing the binding) or after it, and the file's credential lock from
/// before the commit is claimed (Go `BindCodexSIWC`'s `WithFileLock`); `Err` names
/// the file when another holder has that lock ([`super::auth_files::with_codex_lock`]).
/// Blocking.
pub(super) fn commit(
    state: &Management,
    sid: &str,
    flow: &Arc<Flow>,
    tokens: Option<&Tokens>,
    lock: &mut CodexLock,
) -> Result<(), PathBuf> {
    let _guard = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
    if !state.oauth.siwc_is_pending(sid, flow) {
        settled(state, sid);
        return Ok(());
    }
    let Some(tokens) = tokens else {
        fail_session(
            state,
            sid,
            flow,
            "Failed to exchange SIWC authorization code; start a new binding",
        );
        return Ok(());
    };
    let Some(_saving) = state.oauth.claim_siwc_commit(sid, flow) else {
        settled(state, sid);
        return Ok(());
    };
    match write_binding(state, flow, tokens, lock) {
        Ok(()) => {
            state.rt.store().recover_unauthorized(&flow.target_id);
            state.oauth.complete(sid);
            settled(state, sid);
        }
        Err(crate::runtime::credential_store::PatchError::LockBusy(path)) => {
            return Err(path);
        }
        Err(e) => {
            tracing::warn!("SIWC binding was not saved: {e:?}");
            fail_session(
                state,
                sid,
                flow,
                "Failed to save SIWC binding; the target may have changed",
            );
        }
    }
    Ok(())
}

/// Go `Manager.BindCodexSIWC`: re-reads the current credential and its file and
/// replaces only `siwc` and `use_siwc`, while the credential is still the record it
/// was read from (a refresh in between retries on the refreshed file). A failed write
/// publishes nothing.
///
/// ponytail: Go also rejects a target re-registered since the start (its registration
/// epoch, not reproduced here); this checks the same file and provider, the account
/// the binding started with and the account of the tokens, and v8 uploads and deletes
/// fail the binding explicitly.
fn write_binding(
    state: &Management,
    flow: &Flow,
    tokens: &Tokens,
    lock: &mut CodexLock,
) -> Result<(), crate::runtime::credential_store::PatchError> {
    use crate::runtime::credential_store::PatchError;
    let invalid = |message: &str| PatchError::Io(message.into());
    let backend = state.rt.store().credential_backend();
    for _ in 0..8 {
        let mut command = Some(backend.granted_command().map_err(|e| invalid(&e.to_string()))?);
        let current = state
            .rt
            .store()
            .snapshot()
            .into_iter()
            .find(|c| c.id == flow.target_id)
            .ok_or_else(|| invalid("target is missing"))?;
        if !eligible(&current) {
            return Err(invalid("target is no longer a file-backed Codex OAuth credential"));
        }
        let path = path_of(&current).ok_or_else(|| invalid("target is not file-backed"))?;
        if crate::store::credential_store::credential_path_key(path)
            .ok()
            .as_deref()
            != Some(flow.path.as_path())
        {
            return Err(invalid("backing file changed"));
        }
        let disk = command
            .as_ref()
            .unwrap()
            .read(path)
            .map_err(|e| invalid(&format!("read backing file: {e}")))?
            .ok_or_else(|| invalid("target is missing"))?;
        let meta: Map<String, Value> =
            serde_json::from_slice(&disk).map_err(|_| invalid("invalid Codex OAuth file"))?;
        let codex = meta
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("codex"));
        if !codex || !has_outer(&meta) {
            return Err(invalid("invalid Codex OAuth file"));
        }
        let disk_account = meta.get("account_id").and_then(Value::as_str);
        let changed = |account: Option<&str>| account.is_some_and(|a| disk_account != Some(a));
        if changed(current.str("account_id").filter(|a| !a.is_empty())) || changed(flow.account.as_deref()) {
            return Err(invalid("backing account changed"));
        }
        // Whoever answers the sign-in's address chooses the account that signs in.
        let own = disk_account.filter(|a| !a.is_empty());
        let signed_in = signed_in_account(tokens);
        if own.zip(signed_in.as_deref()).is_some_and(|(own, theirs)| own != theirs) {
            return Err(invalid("the signed-in account is not the credential's"));
        }
        let taken = signed_in.as_deref().filter(|_| own.is_none());
        let bytes = codex_siwc::bind_file(&disk, tokens, taken).ok_or_else(|| invalid("invalid Codex OAuth file"))?;
        // The canonical source, not a hydrated cache, supplies binding identity.
        // Retain complete bytes before the first fallible cache/lock effect.
        command
            .as_mut()
            .unwrap()
            .save_documents(&[(path.to_owned(), bytes.clone())])
            .map_err(|e| invalid(&e.to_string()))?;
        command
            .as_mut()
            .unwrap()
            .authorize_completed_source(path, crate::runtime::credential_store::sha256(&bytes))
            .map_err(|e| invalid(&e.to_string()))?;
        lock.hold(path)?;
        match super::auth_files::save_granted_bytes(state, &current, bytes, &mut command) {
            Ok(()) => return Ok(()),
            Err(crate::runtime::credential_store::PatchError::Stale { .. }) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(invalid("the credential kept changing"))
}

/// The account the sign-in was to, as its ID token, else its access token, names it. Both
/// came from the token endpoint over TLS, so no signature is checked.
fn signed_in_account(tokens: &Tokens) -> Option<String> {
    [&tokens.id_token, &tokens.access_token].into_iter().find_map(|token| {
        let claims = jwt_claims(token)?;
        let id = claims.get("https://api.openai.com/auth")?.get("chatgpt_account_id")?;
        id.as_str().filter(|id| !id.is_empty()).map(str::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use super::super::auth_files;
    use super::super::shutdown_tests::{stored_fixture, token_endpoint};
    use super::super::tests::{account_jwt, codex_file, fixture, started_state};
    use super::super::{CallbackRequest, bind, callback};
    use super::*;
    use crate::management::api::v0::credential_sources::{BatchAttempt, credential_batch_locked};
    use std::path::Path;
    use std::time::Duration;

    /// Go `TestSIWCFileMutationRejectsLateExchange`: the exchange has returned and its
    /// commit waits on `disk` while a v8 mutation of the file runs there. The commit
    /// then finds the binding failed and writes nothing: a reupload keeps its bytes,
    /// and a deleted file stays gone. The deletes run the route's own code under the
    /// lock; the upload does what a commit does there.
    ///
    /// Single-threaded, as in the test above: once the preparation lock is taken, the
    /// commit is running on the blocking pool, paused on `disk`.
    #[tokio::test]
    async fn a_late_exchange_lands_nothing_after_a_v8_mutation() {
        let app = axum::Router::new().route(
        "/api/accounts/oauth/token",
        axum::routing::post(|| async {
            r#"{"access_token":"siwc-at","refresh_token":"siwc-rt","id_token":"siwc-id","scope":"openid chatgpt.tokens.use.direct","expires_in":3600}"#
        }),
    );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let hash = |path: &Path| auth_files::hash(&std::fs::read(path).unwrap());
        for operation in ["upload", "delete", "delete-batch"] {
            let (dir, file, state) = fixture(Some(base.clone()));
            state
                .rt
                .store()
                .credential_backend()
                .save(&file.with_file_name("other.json"), codex_file("other").as_bytes())
                .unwrap();
            let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
            let reupload = codex_file("reuploaded");
            let (held_tx, held) = std::sync::mpsc::channel();
            let (go, go_rx) = std::sync::mpsc::channel::<()>();
            let mutation = std::thread::spawn({
                let (state, file, reupload) = (state.clone(), file.clone(), reupload.clone());
                move || {
                    let _disk = state.disk.lock().unwrap();
                    held_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    if operation == "upload" {
                        state.oauth.invalidate_siwc(&file);
                        state
                            .rt
                            .store()
                            .credential_backend()
                            .save(&file, reupload.as_bytes())
                            .unwrap();
                    } else if operation == "delete" {
                        auth_files::delete_locked(&state, "codex.json", &hash(&file)).unwrap();
                    } else {
                        let deletions = ["codex.json", "other.json"].map(|name| {
                            let path = file.with_file_name(name);
                            (hash(&path), path)
                        });
                        let done = credential_batch_locked(&state, &(Vec::new(), deletions.into()));
                        assert!(matches!(done, Ok(BatchAttempt::Done(_))), "{operation}");
                    }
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
            .expect("the commit waits on disk");
            go.send(()).unwrap();
            mutation.join().unwrap();
            tokio::time::timeout(Duration::from_secs(5), lock.lock_owned())
                .await
                .expect("the commit returns");
            let (_, status, completed) = state.oauth.details(&sid).unwrap();
            assert_eq!(
                (status.as_str(), completed),
                ("SIWC binding target changed; start a new binding", false),
                "{operation}"
            );
            if operation == "upload" {
                assert_eq!(std::fs::read_to_string(&file).unwrap(), reupload, "{operation}");
            } else {
                assert!(!file.exists(), "{operation}: the deleted file came back");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn completed_siwc_binding_is_retained_before_cache_identity_or_hydration_effects() {
        for pending in [false, true] {
            let (dir, owner, backend, state) = stored_fixture(None);
            let file = backend.auth_dir().join("codex.json");
            let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
            let flow = state.oauth.siwc(&sid).unwrap();
            let blocked = pending.then(|| crate::testing::block_publication(owner.path().unwrap()));
            if pending {
                assert!(
                    owner
                        .import_yaml("server: {port: 8318}\n", "test", "pending-siwc-cache")
                        .is_err()
                );
            }
            std::fs::remove_file(&file).unwrap();
            std::fs::create_dir(&file).unwrap(); // The old working-identity precheck/restore failed here.
            let tokens = Tokens {
                // No ID token: the access token names the account.
                access_token: account_jwt("old"),
                refresh_token: "siwc-final".into(),
                ..Default::default()
            };
            let mut lock = CodexLock::default();
            commit(&state, &sid, &flow, Some(&tokens), &mut lock).unwrap();
            let (_, status, complete) = state.oauth.details(&sid).unwrap();
            assert!(
                !complete && !status.is_empty(),
                "cache failure cannot acknowledge successful binding"
            );
            let old = state.rt.store().get("codex.json").unwrap();
            assert!(
                state.rt.store().tokens_rejected(&old),
                "withhold the old credential until canonical adoption"
            );
            drop(blocked);
            std::fs::remove_dir(&file).unwrap();
            backend.restore(&file).unwrap();
            let raw: Value = serde_json::from_slice(&backend.read(&file).unwrap().unwrap()).unwrap();
            assert_eq!(raw["siwc"]["refresh_token"], "siwc-final");
            assert_eq!(raw["refresh_token"], "r");
            backend.admit_work().unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap(),
                raw
            );
            drop((lock, state, backend, owner));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn tokens_of_another_account_are_not_written() {
        let (dir, file, state) = fixture(None);
        let before = std::fs::read(&file).unwrap();
        let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
        let flow = state.oauth.siwc(&sid).unwrap();
        let tokens = Tokens {
            access_token: "siwc-at".into(),
            refresh_token: "siwc-rt".into(),
            id_token: account_jwt("other"),
            ..Default::default()
        };
        let mut lock = CodexLock::default();
        commit(&state, &sid, &flow, Some(&tokens), &mut lock).unwrap();
        let (_, status, completed) = state.oauth.details(&sid).unwrap();
        assert_eq!(
            (status.as_str(), completed),
            ("Failed to save SIWC binding; the target may have changed", false)
        );
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An account on one side only is no mismatch, and a credential that names none takes
    /// the tokens' account.
    #[tokio::test]
    async fn a_binding_needs_no_account_on_both_sides() {
        let unnamed = codex_file("old").replace(r#""account_id":"old","#, "");
        let named = codex_file("old");
        for (document, id_token, account) in [
            (&named, "siwc-id".to_owned(), Some("old")),
            (&unnamed, account_jwt("new"), Some("new")),
            (&unnamed, "siwc-id".to_owned(), None),
        ] {
            let (dir, file, state) = fixture(None);
            state
                .rt
                .store()
                .credential_backend()
                .save(&file, document.as_bytes())
                .unwrap();
            state.publish((*state.rt.config()).clone(), None);
            let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
            let flow = state.oauth.siwc(&sid).unwrap();
            let tokens = Tokens {
                access_token: "siwc-at".into(),
                refresh_token: "siwc-rt".into(),
                id_token,
                ..Default::default()
            };
            let mut lock = CodexLock::default();
            commit(&state, &sid, &flow, Some(&tokens), &mut lock).unwrap();
            assert!(state.oauth.details(&sid).unwrap().2, "{account:?}: bound");
            let disk: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(disk["siwc"]["refresh_token"], "siwc-rt", "{account:?}");
            assert_eq!(disk.get("account_id").and_then(Value::as_str), account);
            drop(lock);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Go `BindCodexSIWC` reads, merges and writes the file under its credential lock:
    /// a commit waits while another process's refresh holds it, then binds onto the
    /// file that refresh wrote, so the rotated outer refresh token is kept.
    #[tokio::test]
    async fn a_binding_waits_for_the_credential_lock_and_keeps_a_rotated_token() {
        let base = token_endpoint().await;
        let (dir, file, state) = fixture(Some(base));
        let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
        let held = ck_provider::codex_siwc_bind::lock_file(&file).unwrap();
        let req = CallbackRequest {
            state: sid.clone(),
            code: "c".into(),
            client_id: "oaiapp_issued".into(),
            ..Default::default()
        };
        assert_eq!(callback(&state, &req, None).unwrap(), Ok(()));
        crate::runtime::credential_store::refresh::lock_waited(&file).await;
        let waiting = state.rt.store().credential_backend().read(&file).unwrap().unwrap();
        let waiting: Value = serde_json::from_slice(&waiting).unwrap();
        assert_eq!(waiting["siwc"]["refresh_token"], "siwc-rt", "stored before the wait");
        assert!(!state.oauth.cancel(&sid), "a stored binding is past cancelling");
        // The other process's refresh spends "r" and writes "r2" under the lock.
        let rotated = codex_file("old").replace(r#""refresh_token":"r""#, r#""refresh_token":"r2""#);
        state
            .rt
            .store()
            .credential_backend()
            .save(&file, rotated.as_bytes())
            .unwrap();
        drop(held);
        let bound = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let disk: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                // The file is written before the commit ends; removing the directory
                // while it still publishes fails.
                if disk.get("siwc").is_some() && state.oauth.details(&sid).is_some_and(|d| d.2) {
                    return disk;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the binding lands once the lock is free");
        assert_eq!(
            (&bound["refresh_token"], &bound["siwc"]["refresh_token"]),
            (&Value::from("r2"), &Value::from("siwc-rt"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
