//! Saving an edited credential.
use super::codex_lock::CodexLock;
use super::document::{Committed, hash, hex};
use super::go_doc::{apply_changes, go_set_path, merge_codex_from_disk};
use super::record::path_of;
use super::reply::Refusal;
use super::source::read_file;
use crate::management::api::Management;
use crate::runtime::credential_store::{Commit, PatchError, Saved};
use ck_provider::credential::{Credential, DISABLED_REASON};
use ck_provider::credentials;
use ck_provider::gostr::GoStr;
use ck_provider::json::GoValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::PoisonError;

/// Records a disable/enable through the status or fields endpoints (`None`: the
/// patched value was not a boolean, so Go leaves the state alone).
pub(super) fn note_disabled(state: &Management, id: &str, disabled: Option<bool>) {
    let mut noted = state.disabled_via_api.lock().unwrap_or_else(PoisonError::into_inner);
    match disabled {
        Some(true) => {
            noted.insert(id.to_owned());
        }
        Some(false) => {
            noted.remove(id);
        }
        None => {}
    }
}

/// What an edit answers with. An edit that leaves no credential in the document has none.
pub(super) fn committed(saved: Option<Saved>) -> Result<Committed, Refusal> {
    let (credential, digest) = saved.ok_or_else(Refusal::missing)?;
    let hash = hex(&digest);
    Ok(Committed { credential, hash })
}

pub(super) fn patch_error(e: PatchError) -> Refusal {
    match e {
        PatchError::NotFound => Refusal::missing(),
        PatchError::Changed => Refusal::changed(),
        PatchError::Stale { .. } => Refusal::busy("the credential changed meanwhile; retry"),
        PatchError::Io(reason) => Refusal::store(format!("failed to update the credential: {reason}")),
        other => Refusal::store(format!("failed to update the credential: {other:?}")),
    }
}

/// Go stores a record under its file's credential lock when its provider or metadata
/// type is `codex` (`PersistCodexAuthFile`), token-less records included.
pub(super) fn codex_record(provider: &str, metadata: &Map<String, Value>) -> bool {
    provider.trim().go_eq_fold("codex")
        || metadata
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.trim().go_eq_fold("codex"))
}

/// A change of status clears the old reason unless the request supplies one.
fn set_disabled(
    doc: &mut BTreeMap<String, GoValue>,
    metadata: &Map<String, Value>,
    target: &Credential,
    literals: &[(Vec<String>, GoValue)],
) {
    let Some(Value::Bool(disabled)) = metadata.get("disabled") else {
        return;
    };
    doc.insert("disabled".into(), GoValue::Bool(*disabled));
    if literals.iter().any(|(path, _)| path[0] == DISABLED_REASON) {
        return;
    }
    if *disabled != target.disabled {
        doc.remove(DISABLED_REASON);
    } else if target.suspended() {
        // A suspension whose save failed is held in memory only.
        doc.entry(DISABLED_REASON.into())
            .or_insert_with(|| GoValue::from_json(&target.metadata[DISABLED_REASON]));
    }
}

/// Go `Manager.Modify` for an auth file: edits the stored document and registers its
/// re-synthesis in place of `target`, only while `target` is still the current record
/// (`Stale` otherwise, and the caller retries on the record as it is now). Only this
/// credential is re-read; a whole-folder rescan could publish a token a concurrent
/// refresh had already replaced.
///
/// The edit is what differs from `target`'s metadata to `metadata`, then the patched
/// `literals` as the request wrote them; everything else keeps the stored text, numbers
/// included. An equal document leaves the file as it is, and the record is published all
/// the same. Codex records go through `PersistCodexAuthFile`, which keeps the disk's
/// credentials first, under the file's credential lock, which `lock` holds or this takes
/// without waiting ([`PatchError::LockBusy`] when another holder has it). A document whose
/// hash is not `expected` is left as it is ([`PatchError::Changed`]). Blocking.
pub(super) fn save_file_backed(
    state: &Management,
    target: &Credential,
    metadata: &Map<String, Value>,
    literals: &[(Vec<String>, GoValue)],
    expected: Option<&str>,
    lock: &mut CodexLock,
) -> Result<Option<Saved>, PatchError> {
    let path = path_of(target).ok_or(PatchError::ConfigBacked)?;
    // Go `PersistCodexAuthFile`: a Codex record is read, merged and written under the
    // file's credential lock, so a refresh holding it (here or in another process)
    // lands before this read or after this write, never between.
    if codex_record(&target.provider, metadata) {
        lock.hold(path)?;
    }
    let existing = read_file(state, path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => PatchError::NotFound,
        _ => PatchError::Io(e.to_string()),
    })?;
    if expected.is_some_and(|expected| hash(&existing) != expected) {
        return Err(PatchError::Changed);
    }
    let commit = edited(target, metadata, literals, &existing)?;
    commit_bytes(state, target, commit, None)
}

/// The document that the edit to `metadata` and `literals` makes of `target`'s stored bytes
/// `existing` (see [`save_file_backed`]).
pub(super) fn edited(
    target: &Credential,
    metadata: &Map<String, Value>,
    literals: &[(Vec<String>, GoValue)],
    existing: &[u8],
) -> Result<Commit, PatchError> {
    let held: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(existing).into();
    let Some(Ok(mut stored)) = GoValue::parse(existing).map(GoValue::into_object) else {
        return Err(PatchError::Io("the stored auth file is not a JSON object".into()));
    };
    ck_provider::credentials::normalize_document(&mut stored);
    let mut doc = stored.clone();
    apply_changes(&mut doc, &target.metadata, metadata);
    for (parts, value) in literals {
        go_set_path(&mut doc, parts, value.clone());
    }
    set_disabled(&mut doc, metadata, target, literals);
    let codex = target.provider.go_eq_fold("codex")
        || matches!(doc.get("type"), Some(GoValue::String(t)) if t.trim().go_eq_fold("codex"));
    if codex && !stored.is_empty() {
        merge_codex_from_disk(&stored, &mut doc);
    }
    let doc = GoValue::Object(doc);
    let bytes = doc.marshal();
    // Go compares Codex bytes exactly and other records as decoded documents.
    let unchanged = if codex {
        existing == bytes
    } else {
        GoValue::parse(existing).is_some_and(|old| old == doc)
    };
    // A document the auth loader cannot read would drop the credential, written or not:
    // an equal save still publishes what these bytes synthesize.
    if serde_json::from_slice::<Map<String, Value>>(&bytes).is_err() {
        return Err(PatchError::Io("the saved auth file could not be read back".into()));
    }
    Ok(Commit {
        bytes,
        write: !unchanged,
        disk: Some(Some(held)),
    })
}

/// Writes `bytes` as `target`'s file and registers their re-synthesis in its place,
/// while `target` is still the current record (see [`save_file_backed`]).
pub(in crate::management::api) fn save_granted_bytes(
    state: &Management,
    target: &Credential,
    bytes: Vec<u8>,
    command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
) -> Result<(), PatchError> {
    if !command.as_ref().is_some_and(|command| command.is_grant()) {
        return Err(PatchError::Io("consumed-grant admission required".into()));
    }
    let commit = Commit {
        bytes,
        write: true,
        disk: None,
    };
    commit_bytes(state, target, commit, Some(command)).map(drop)
}

/// The credential that `bytes` synthesize as the document at `path`, and whether it is Go's
/// fallback for a document no synthesizer claims.
pub(super) fn synthesized(
    state: &Management,
    path: &Path,
    bytes: &[u8],
) -> Result<(Option<Credential>, bool), PatchError> {
    let cfg = state.rt.config();
    match credentials::from_file(&cfg, &cfg.auth_dir, path, bytes) {
        Ok(Some(c)) => Ok((Some(c), false)),
        Ok(None) => Ok((credentials::upload_fallback(&cfg.auth_dir, path, bytes), true)),
        Err(e) => Err(PatchError::Io(e)),
    }
}

/// Commits `commit` for `target`, publishing the credential its bytes synthesize.
fn commit_bytes(
    state: &Management,
    target: &Credential,
    commit: Commit,
    admitted: Option<&mut Option<crate::store::credential_store::CredentialCommand<'_>>>,
) -> Result<Option<Saved>, PatchError> {
    let Some(path) = path_of(target).map(Path::to_path_buf) else {
        return Err(PatchError::ConfigBacked);
    };
    let (next, fallback) = synthesized(state, &path, &commit.bytes)?;
    let kept = next.is_some();
    let saved = match admitted {
        Some(command) => {
            state
                .rt
                .store()
                .commit_file_backed_admitted(command, &target.id, target.revision, commit, next)?
        }
        None => state
            .rt
            .store()
            .commit_file_backed(&target.id, target.revision, commit, next)?,
    };
    let mut fallbacks = state.fallbacks.lock().unwrap_or_else(PoisonError::into_inner);
    fallbacks.remove(&path);
    if fallback && kept {
        fallbacks.insert(path);
    }
    state.credential_changes.notify_one();
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::super::codex_lock::CodexLock;
    use super::super::fixtures::{edit, management, on_disk, refresh};
    use super::*;
    use crate::runtime::credential_store::PatchError;
    use ck_provider::credential::Credential;
    use ck_provider::json::GoValue;
    use serde_json::json;

    /// An edit that leaves the document as it is writes nothing: no new inode or mtime, and
    /// the record is published all the same.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unchanged_save_writes_nothing() {
        use std::os::unix::fs::MetadataExt;
        let (state, dir) = management(
            "unchanged",
            &[("a.json", "{\"type\":\"claude\",\"disabled\":false,\"x\":0}\n")],
        );
        let file = dir.join("a.json");
        let stamp = || {
            let m = std::fs::metadata(&file).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec(), std::fs::read(&file).unwrap())
        };
        let before = stamp();
        let current = state.rt.store().get("a.json").unwrap();
        let literals = [(vec!["x".to_owned()], GoValue::Number("0".into()))];
        std::thread::sleep(std::time::Duration::from_millis(20));
        save_file_backed(
            &state,
            &current,
            &current.metadata,
            &literals,
            None,
            &mut CodexLock::default(),
        )
        .unwrap();
        assert_eq!(stamp(), before);
        assert_eq!(
            state.rt.store().credential_backend().read(&file).unwrap().unwrap(),
            before.3
        );
        // Go's manager publishes the record all the same.
        assert!(state.rt.store().get("a.json").unwrap().revision > current.revision);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An equal document is not written, and the saved record is published all the same: a
    /// document changed to the same state behind its back reaches memory.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_equal_save_still_publishes_the_record() {
        use std::os::unix::fs::MetadataExt;
        let (state, dir) = management("equal-publish", &[("a.json", r#"{"type":"claude","disabled":false}"#)]);
        let file = dir.join("a.json");
        let backend = state.rt.store().credential_backend();
        let stamp = || {
            let m = std::fs::metadata(&file).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec(), std::fs::read(&file).unwrap())
        };
        // A durable change made before publication already matches the requested state.
        backend.save(&file, br#"{"type":"claude","disabled":true}"#).unwrap();
        let before = stamp();
        let a = state.rt.store().get("a.json").unwrap();
        assert!(!a.disabled);
        let mut meta = a.metadata.clone();
        meta.insert("disabled".into(), true.into());
        std::thread::sleep(std::time::Duration::from_millis(20));
        save_file_backed(&state, &a, &meta, &[], None, &mut CodexLock::default()).unwrap();
        assert_eq!(stamp(), before);
        assert_eq!(backend.read(&file).unwrap().unwrap(), before.3);
        assert!(state.rt.store().get("a.json").unwrap().disabled);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An edit writes into the stored document: the numbers it does not change keep their
    /// text, also where serde's copy is rounded, beside a changed member too.
    #[tokio::test]
    async fn an_edit_keeps_the_text_of_the_numbers_it_leaves() {
        let document = r#"{"type":"claude","big":18446744073709553665,"obj":{"dec":1.50,"n":1e2}}"#;
        let (state, dir) = management("numbers", &[("a.json", document)]);
        let fields = r#"{"obj.n":2.50,"huge":123456789012345678901234567890}"#;
        edit(&state, "a.json", fields).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.json")).unwrap(),
            r#"{"big":18446744073709553665,"disabled":false,"huge":123456789012345678901234567890,"obj":{"dec":1.50,"n":2.50},"type":"claude"}"#
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_integer_survives_an_edit_and_token_refresh() {
        let (state, dir) = management("integer", &[("a.json", r#"{"type":"claude","access_token":"old"}"#)]);
        edit(&state, "a.json", r#"{"opaque":9007199254740993}"#).await.unwrap();
        let exact = json!(9_007_199_254_740_993_u64);
        assert_eq!(on_disk(&dir, "a.json")["opaque"], exact);
        refresh(&state, "a.json", "new");
        let saved = on_disk(&dir, "a.json");
        assert_eq!(saved["access_token"], "new");
        assert_eq!(saved["opaque"], exact);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_edit_keeps_the_stored_or_requested_reason() {
        let document = r#"{"type":"claude","disabled":true,"disabled_reason":{"n":1.50}}"#;
        let (state, dir) = management("reason", &[("a.json", document)]);
        for (fields, reason) in [
            (r#"{"note":"edited"}"#, r#"{"n":1.50}"#),
            (r#"{"disabled_reason.n":2.50}"#, r#"{"n":2.50}"#),
            (r#"{"disabled":false,"disabled_reason":"manual"}"#, r#""manual""#),
            (r#"{"note":"still enabled"}"#, r#""manual""#),
        ] {
            edit(&state, "a.json", fields).await.unwrap();
            let saved = std::fs::read_to_string(dir.join("a.json")).unwrap();
            assert!(saved.contains(&format!(r#""disabled_reason":{reason}"#)), "{saved}");
        }
        edit(&state, "a.json", r#"{"disabled":true}"#).await.unwrap();
        assert!(on_disk(&dir, "a.json").get(DISABLED_REASON).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A suspension whose save failed is in memory only: an edit writes it with its reason.
    #[tokio::test]
    async fn an_edit_saves_a_suspension_held_in_memory() {
        let (state, dir) = management("suspended", &[("a.json", r#"{"type":"claude"}"#)]);
        let mut held = Credential::clone(&state.rt.store().get("a.json").unwrap());
        held.suspend();
        save_file_backed(&state, &held, &held.metadata, &[], None, &mut CodexLock::default()).unwrap();
        let saved = on_disk(&dir, "a.json");
        assert_eq!(saved["disabled"], true);
        assert_eq!(saved[DISABLED_REASON], held.metadata[DISABLED_REASON]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Go `Manager.Modify` (`d69962e4`): a refresh that commits after a patch read the
    /// record makes the patch stale instead of being overwritten, for an in-place edit
    /// and for a changed `type` alike; the retry on the current record keeps both.
    #[tokio::test]
    async fn a_refresh_after_a_patch_read_the_record_is_never_overwritten() {
        let (state, dir) = management("stale", &[("a.json", r#"{"type":"claude","access_token":"fake-0"}"#)]);
        for (round, retyped) in [(1, false), (2, true)] {
            let read = state.rt.store().get("a.json").unwrap();
            let token = format!("fake-{round}");
            refresh(&state, "a.json", &token);
            let edit = |c: &Credential| {
                let mut meta = c.metadata.clone();
                meta.insert(format!("note_{round}"), round.into());
                if retyped {
                    meta.insert("type".into(), "codex".into());
                }
                meta
            };
            let stale = save_file_backed(&state, &read, &edit(&read), &[], None, &mut CodexLock::default());
            assert!(matches!(stale, Err(PatchError::Stale { .. })), "{stale:?}");
            assert_eq!(on_disk(&dir, "a.json")["access_token"], token.as_str());
            assert_eq!(
                state.rt.store().get("a.json").unwrap().metadata["access_token"],
                token.as_str()
            );
            let current = state.rt.store().get("a.json").unwrap();
            save_file_backed(&state, &current, &edit(&current), &[], None, &mut CodexLock::default()).unwrap();
            let saved = on_disk(&dir, "a.json");
            assert_eq!(
                (saved["access_token"].as_str(), &saved[format!("note_{round}")]),
                (Some(token.as_str()), &json!(round))
            );
        }
        assert_eq!(state.rt.store().get("a.json").unwrap().provider, "codex");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
