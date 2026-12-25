//! Saving an edited credential.
use super::codex_lock::CodexLock;
use super::document::{Committed, hash, hex};
use super::go_doc::{go_json_equal, go_map, go_set_path, merge_codex_from_disk, normalize_go};
use super::record::path_of;
use super::reply::Refusal;
use super::source::read_file;
use crate::management::api::Management;
use crate::runtime::credential_store::{Commit, PatchError, Saved};
use ck_provider::credential::Credential;
use ck_provider::credentials;
use ck_provider::gostr::GoStr;
use ck_provider::json::GoValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, PoisonError};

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

/// Go's Save ends with `Metadata["disabled"] = auth.Disabled`: a patched `disabled` never
/// reaches the file as sent. A credential enabled here, or disabled here while enabled, no
/// longer carries the reason the server disabled it for.
fn set_disabled(doc: &mut BTreeMap<String, GoValue>, metadata: &Map<String, Value>, target: &Credential) {
    let Some(Value::Bool(disabled)) = metadata.get("disabled") else {
        return;
    };
    doc.insert("disabled".into(), GoValue::Bool(*disabled));
    if !(*disabled && target.disabled) {
        doc.remove(ck_provider::credential::DISABLED_REASON);
    }
}

fn object(value: Option<GoValue>) -> Option<BTreeMap<String, GoValue>> {
    value.and_then(|value| value.into_object().ok())
}

/// What is known of the numbers in `target`'s document, whose stored bytes `existing` have
/// the digest `held`: the document of the last save, or the one the record was loaded from.
fn known_document(
    state: &Management,
    target: &Credential,
    existing: &[u8],
    held: [u8; 32],
) -> (Option<Arc<GoValue>>, Option<GoValue>) {
    let provenance = state
        .rt
        .store()
        .provenance(&target.id)
        .filter(|p| p.revision == target.revision);
    let normalized = |doc: Option<BTreeMap<String, GoValue>>| {
        let mut doc = doc?;
        normalize_go(&mut doc);
        Some(GoValue::Object(doc))
    };
    match provenance {
        Some(p) if p.loaded => {
            let doc = p.doc.and_then(|d| object(Some(GoValue::clone(&d))));
            (None, normalized(doc))
        }
        Some(p) if p.doc.is_some() => (p.doc, None),
        Some(p) if p.sha256 == held => (None, normalized(object(GoValue::parse(existing)))),
        _ => (None, None),
    }
}

/// Go `Manager.Modify` for an auth file: writes `metadata` and registers the file's
/// re-synthesis in place of `target`, only while `target` is still the current record
/// (`Stale` otherwise, and the caller retries on the record as it is now). Only this
/// credential is re-read; a whole-folder rescan could publish a token a concurrent
/// refresh had already replaced.
///
/// The bytes are Go's `FileTokenStore.Save` (sdk/auth/filestore.go): `json.Marshal`
/// of the metadata as Go holds it and the patched `literals` as decoded, aliases under
/// their canonical names. Go's numbers come from the credential's [`Provenance`]: the
/// document the last save committed, or the float64 reading of the bytes it was loaded
/// from while the file still holds them, with any token refresh's values in place. A
/// non-integer number with neither refuses the save. An equal document leaves the file as it is, and
/// the record is published all the same. Codex records go through
/// `PersistCodexAuthFile`, which keeps the disk's credentials first, under the file's
/// credential lock, which `lock` holds or this takes without waiting
/// ([`PatchError::LockBusy`] when another holder has it). A document whose hash is not
/// `expected` is left as it is ([`PatchError::Changed`]). Blocking.
///
/// [`Provenance`]: crate::runtime::state::Provenance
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
    let commit = edited(state, target, metadata, literals, &existing)?;
    commit_bytes(state, target, commit, None)
}

/// The document that `metadata` and `literals` make of `target`'s stored bytes `existing`
/// (see [`save_file_backed`]).
pub(super) fn edited(
    state: &Management,
    target: &Credential,
    metadata: &Map<String, Value>,
    literals: &[(Vec<String>, GoValue)],
    existing: &[u8],
) -> Result<Commit, PatchError> {
    let held: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(existing).into();
    let (prior, loaded) = known_document(state, target, existing, held);
    let mut unproven = Vec::new();
    let mut doc = go_map(
        metadata,
        prior.as_deref(),
        loaded.as_ref(),
        &mut Vec::new(),
        &mut unproven,
    );
    for (parts, value) in literals {
        go_set_path(&mut doc, parts, value.clone());
    }
    // A patched value replaces whatever it covers.
    unproven.retain(|at| !literals.iter().any(|(parts, _)| at.starts_with(parts)));
    if !unproven.is_empty() {
        return Err(PatchError::Io(
            "the auth file changed since it was loaded; retry after it reloads".into(),
        ));
    }
    set_disabled(&mut doc, metadata, target);
    let codex = target.provider.go_eq_fold("codex")
        || matches!(doc.get("type"), Some(GoValue::String(t)) if t.trim().go_eq_fold("codex"));
    if codex && let Some(disk) = object(GoValue::parse_f64(existing)).filter(|d| !d.is_empty()) {
        merge_codex_from_disk(&disk, &mut doc);
    }
    normalize_go(&mut doc);
    let doc = GoValue::Object(doc);
    let bytes = doc.marshal();
    // Go compares Codex bytes exactly and other records as decoded documents.
    let unchanged = if codex {
        existing == bytes
    } else {
        GoValue::parse(existing).is_some_and(|old| go_json_equal(&old, &doc))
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
        doc: Some(Arc::new(doc)),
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
        doc: None,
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
    use super::super::fixtures::{management, on_disk, refresh};
    use super::*;
    use crate::runtime::credential_store::PatchError;
    use ck_provider::credential::Credential;
    use ck_provider::json::GoValue;
    use serde_json::{Map, Value, json};

    /// Go's store leaves a file whose document is unchanged alone (`jsonEqual`, numbers
    /// as float64): no new inode or mtime, and the record is published all the same.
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
        let literals = [(vec!["x".to_owned()], GoValue::Number("-0".into()))];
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

    /// Go `FileTokenStore.Save` skips writing an equal document, and the manager still
    /// publishes the saved record: a file edited to the same state behind its back, and
    /// an integer float64 cannot tell from the file's, both reach memory.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_equal_save_still_publishes_the_record() {
        use std::os::unix::fs::MetadataExt;
        let (state, dir) = management(
            "equal-publish",
            &[
                ("a.json", r#"{"type":"claude","disabled":false}"#),
                ("b.json", r#"{"type":"claude","request_retry":9007199254740992}"#),
            ],
        );
        let stamp = |file: &str| {
            let m = std::fs::metadata(dir.join(file)).unwrap();
            (
                m.ino(),
                m.mtime(),
                m.mtime_nsec(),
                std::fs::read(dir.join(file)).unwrap(),
            )
        };
        // A durable change made before publication already matches the requested state.
        state
            .rt
            .store()
            .credential_backend()
            .save(&dir.join("a.json"), br#"{"type":"claude","disabled":true}"#)
            .unwrap();
        let before = stamp("a.json");
        let a = state.rt.store().get("a.json").unwrap();
        assert!(!a.disabled);
        let mut meta = a.metadata.clone();
        meta.insert("disabled".into(), true.into());
        std::thread::sleep(std::time::Duration::from_millis(20));
        save_file_backed(&state, &a, &meta, &[], None, &mut CodexLock::default()).unwrap();
        assert_eq!(stamp("a.json"), before);
        assert_eq!(
            state
                .rt
                .store()
                .credential_backend()
                .read(&dir.join("a.json"))
                .unwrap()
                .unwrap(),
            before.3
        );
        assert!(state.rt.store().get("a.json").unwrap().disabled);

        // 9007199254740993 reads as 9007199254740992 in float64: equal, not written,
        // and the next save writes the integer Go kept.
        let before = stamp("b.json");
        let b = state.rt.store().get("b.json").unwrap();
        let mut meta = b.metadata.clone();
        meta.insert("request_retry".into(), 9_007_199_254_740_993_u64.into());
        let literals = [(
            vec!["request_retry".to_owned()],
            GoValue::Number("9007199254740993".into()),
        )];
        std::thread::sleep(std::time::Duration::from_millis(20));
        save_file_backed(&state, &b, &meta, &literals, None, &mut CodexLock::default()).unwrap();
        assert_eq!(stamp("b.json"), before);
        assert_eq!(
            state
                .rt
                .store()
                .credential_backend()
                .read(&dir.join("b.json"))
                .unwrap()
                .unwrap(),
            before.3
        );
        let b = state.rt.store().get("b.json").unwrap();
        assert_eq!(b.metadata["request_retry"], 9_007_199_254_740_993_u64);
        let mut meta = b.metadata.clone();
        meta.insert("disabled".into(), true.into());
        save_file_backed(&state, &b, &meta, &[], None, &mut CodexLock::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("b.json")).unwrap(),
            r#"{"disabled":true,"request_retry":9007199254740993,"type":"claude"}"#
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Go's in-memory numbers survive what does not reload the record: a watcher read of
    /// the file half-written (the record is kept, not rebuilt), and a token refresh,
    /// which changes only the keys it patches.
    #[tokio::test]
    async fn numbers_survive_incomplete_reads_and_refreshes() {
        let (state, dir) = management(
            "provenance-kept",
            &[
                ("a.json", r#"{"type":"claude","request_retry":1}"#),
                ("b.json", r#"{"type":"claude","request_retry":1}"#),
                ("big.json", r#"{"type":"claude","x":18446744073709553665}"#),
            ],
        );
        let save = |id: &str, meta: Map<String, Value>, literals: &[(Vec<String>, GoValue)]| {
            let current = state.rt.store().get(id).unwrap();
            let mut next = current.metadata.clone();
            next.extend(meta);
            save_file_backed(&state, &current, &next, literals, None, &mut CodexLock::default()).unwrap();
        };
        let exact = |id: &str| {
            let literals = [(
                vec!["request_retry".to_owned()],
                GoValue::Number("9007199254740993".into()),
            )];
            save(
                id,
                Map::from_iter([("request_retry".into(), 9_007_199_254_740_993_u64.into())]),
                &literals,
            );
        };
        let disable = |id: &str| save(id, Map::from_iter([("disabled".into(), true.into())]), &[]);
        let want = r#"{"disabled":true,"request_retry":9007199254740993,"type":"claude"}"#;

        // Truncated, read by the watcher (the record is kept), then restored.
        exact("a.json");
        let saved = std::fs::read(dir.join("a.json")).unwrap();
        std::fs::write(dir.join("a.json"), b"").unwrap();
        crate::management::watching::reload(&state).unwrap();
        std::fs::write(dir.join("a.json"), &saved).unwrap();
        disable("a.json");
        assert_eq!(std::fs::read_to_string(dir.join("a.json")).unwrap(), want);

        // A refresh after the save.
        exact("b.json");
        refresh(&state, "b.json", "fake-refreshed");
        disable("b.json");
        let got = on_disk(&dir, "b.json");
        assert_eq!(got["access_token"], "fake-refreshed");
        assert!(
            std::fs::read_to_string(dir.join("b.json"))
                .unwrap()
                .contains(r#""request_retry":9007199254740993"#)
        );

        // A refresh after the load: Go's float64 of the loaded text, not of serde's.
        refresh(&state, "big.json", "fake-refreshed");
        disable("big.json");
        assert!(
            std::fs::read_to_string(dir.join("big.json"))
                .unwrap()
                .contains(r#""x":18446744073709556000"#)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Stored numbers survive stale edits to disposable working files.
    #[tokio::test]
    async fn numbers_follow_the_record_not_the_file() {
        let (state, dir) = management(
            "provenance",
            &[
                ("a.json", r#"{"type":"claude","request_retry":1}"#),
                ("big.json", r#"{"type":"claude","x":18446744073709553665}"#),
                ("edited.json", r#"{"type":"claude","x":18446744073709553665}"#),
            ],
        );
        let disable = |id: &str| {
            let current = state.rt.store().get(id).unwrap();
            let mut meta = current.metadata.clone();
            meta.insert("disabled".into(), true.into());
            save_file_backed(&state, &current, &meta, &[], None, &mut CodexLock::default())
        };
        // The saved integer survives bytes appended behind the watcher's back.
        let a = state.rt.store().get("a.json").unwrap();
        let mut meta = a.metadata.clone();
        meta.insert("request_retry".into(), 9_007_199_254_740_993_u64.into());
        let literals = [(
            vec!["request_retry".to_owned()],
            GoValue::Number("9007199254740993".into()),
        )];
        save_file_backed(&state, &a, &meta, &literals, None, &mut CodexLock::default()).unwrap();
        let mut text = std::fs::read(dir.join("a.json")).unwrap();
        text.extend_from_slice(b"  \n");
        std::fs::write(dir.join("a.json"), text).unwrap();
        disable("a.json").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.json")).unwrap(),
            r#"{"disabled":true,"request_retry":9007199254740993,"type":"claude"}"#
        );
        // Loaded and unchanged: Go's float64 of the loaded text (serde's default parse
        // reads 18446744073709551616).
        disable("big.json").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("big.json")).unwrap(),
            r#"{"disabled":true,"type":"claude","x":18446744073709556000}"#
        );
        // A stale working file cannot replace the durable loaded document.
        std::fs::write(dir.join("edited.json"), r#"{"type":"claude","x":18446744073709551617}"#).unwrap();
        disable("edited.json").unwrap();
        let saved = state
            .rt
            .store()
            .credential_backend()
            .read(&dir.join("edited.json"))
            .unwrap()
            .unwrap();
        assert_eq!(
            String::from_utf8(saved).unwrap(),
            r#"{"disabled":true,"type":"claude","x":18446744073709556000}"#
        );
        assert!(state.rt.store().get("edited.json").unwrap().disabled);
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
