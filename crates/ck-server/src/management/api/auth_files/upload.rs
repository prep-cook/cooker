//! Credential file upload.
use super::record::{ends_json, unsafe_name};
use super::reply::{Refusal, blocking};
use super::save::codex_record;
use super::secrets::{
    SENSITIVE_NAME, SENSITIVE_NOTE, UNUSABLE_PROXY, sensitive_name, sensitive_note, upload_proxy_error,
};
use crate::management::api::admin::AdminError;
use crate::management::api::v0::credential_sources;
use crate::management::api::v0::credentials::types::{RefusedFile, Uploaded};
use crate::management::api::{Management, multipart};
use axum::body::Bytes;
use ck_provider::credential::Credential;
use ck_provider::credentials;
use ck_provider::gostr::GoStr as _;
use ck_provider::json::GoValue;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What has to be stored for an upload to go on.
#[derive(Clone)]
pub(in crate::management::api) enum Condition {
    /// No document of the uploaded names.
    New,
    /// The document with this hash, which one file replaces.
    Replace(String),
}

/// What an upload carries.
pub(in crate::management::api) enum Sent {
    /// One document and its name.
    Document(String, Bytes),
    /// The files of a form.
    Form(Vec<multipart::FilePart>),
}

/// Files to store, each by name with the bytes to store, and the refused ones.
type Checked = (Vec<(String, Vec<u8>)>, Vec<RefusedFile>);

fn sensitive(detail: &str) -> Refusal {
    Refusal::new(400, "sensitive_value", detail)
}

fn unusable(detail: &str) -> Refusal {
    Refusal::new(400, "invalid_value", detail).at("/proxy_url")
}

/// Checks the files of a form, before any is stored: a secret or a card number in any name,
/// then in any note, then an unusable proxy address, refuses them all. Another fault of one
/// file among several is reported.
fn check_form(state: &Management, files: &[multipart::FilePart]) -> Result<Checked, Refusal> {
    let named = |p: &multipart::FilePart| sensitive_name(state, p.filename.trim(), p.filename.trim());
    let noted = |p: &multipart::FilePart| sensitive_note(state, multipart::go_base(p.filename.trim()), &p.data);
    let proxied = |p: &multipart::FilePart| {
        upload_proxy_error(state, multipart::go_base(p.filename.trim()), &p.data, UNUSABLE_PROXY)
    };
    if files.iter().any(named) {
        return Err(sensitive(SENSITIVE_NAME));
    }
    if files.iter().any(noted) {
        return Err(sensitive(SENSITIVE_NOTE));
    }
    if let Some(detail) = files.iter().find_map(proxied) {
        return Err(unusable(detail));
    }
    let mut names = BTreeSet::new();
    let name_of = |p: &multipart::FilePart| {
        let name = multipart::go_base(p.filename.trim());
        if cfg!(windows) {
            name.go_lower()
        } else {
            name.to_owned()
        }
    };
    if !files.iter().all(|p| names.insert(name_of(p))) {
        return Err(Refusal::invalid("two files have the same name"));
    }
    let (mut documents, mut failed) = (Vec::new(), Vec::new());
    for part in files {
        let name = multipart::go_base(part.filename.trim()).to_owned();
        let checked = if ends_json(&name) {
            stored_bytes(state, &name, &part.data)
        } else {
            Err(Refusal::invalid("file must be .json"))
        };
        match checked {
            Ok(bytes) => documents.push((name, bytes)),
            Err(refused) => failed.push((name, refused)),
        }
    }
    if documents.is_empty() {
        let first = failed.into_iter().next().map(|(_, refusal)| refusal);
        return Err(first.unwrap_or_else(|| Refusal::invalid("no files uploaded")));
    }
    let failed = failed
        .into_iter()
        .map(|(name, Refusal { code, detail, .. })| RefusedFile { name, code, detail })
        .collect();
    Ok((documents, failed))
}

/// Checks one document that is sent as the body.
fn check_document(state: &Management, name: &str, data: &[u8]) -> Result<Checked, Refusal> {
    let name = name.trim();
    if unsafe_name(name) {
        return Err(Refusal::invalid("invalid name"));
    }
    if !ends_json(name) {
        return Err(Refusal::invalid("name must end with .json"));
    }
    if sensitive_name(state, name, name) {
        return Err(sensitive(SENSITIVE_NAME));
    }
    if sensitive_note(state, name, data) {
        return Err(sensitive(SENSITIVE_NOTE));
    }
    if let Some(detail) = upload_proxy_error(state, name, data, UNUSABLE_PROXY) {
        return Err(unusable(detail));
    }
    Ok((vec![(name.to_owned(), stored_bytes(state, name, data)?)], Vec::new()))
}

/// Go `writeAuthFile`: validates every file ([`prepare_upload`]), then stores the valid ones
/// together, or none of them when `condition` does not hold for one.
pub(in crate::management::api) async fn upload(
    state: &Arc<Management>,
    sent: Sent,
    condition: Condition,
) -> Result<Uploaded, AdminError> {
    if let (Sent::Form(files), Condition::Replace(_)) = (&sent, &condition)
        && files.len() > 1
    {
        let detail = "If-Match names one document: send one file, or If-None-Match: * for new ones";
        return Err(Refusal::new(400, "invalid_if_match", detail).answer(state));
    }
    let checked = blocking(state, move |state| match &sent {
        Sent::Document(name, data) => check_document(state, name, data),
        Sent::Form(files) => check_form(state, files),
    });
    let (documents, failed) = checked.await.map_err(|refused| refused.answer(state))?;
    let saved: Vec<String> = documents.iter().map(|(name, _)| name.clone()).collect();
    let dir = state.rt.store().credential_backend().auth_dir();
    let documents = documents.into_iter().map(|(name, bytes)| {
        let path = dir.join(&name);
        let (if_match, if_none_match) = match &condition {
            Condition::New => (None, true),
            Condition::Replace(hash) => (Some(hash.clone()), false),
        };
        let document = credential_sources::CredentialDocument {
            name,
            data: String::new(),
            if_match,
            if_none_match,
        };
        (document, path, bytes)
    });
    credential_sources::commit_credentials(state, (documents.collect(), Vec::new())).await?;
    Ok(Uploaded { saved, failed })
}

/// An upload ready to write: its path, bytes and credential, and whether it is a Codex
/// record.
type Upload = (PathBuf, Vec<u8>, Option<Credential>, bool);

/// Go `buildAuthFromFileData`'s checks on an upload, and the bytes Go's store writes.
/// An invalid file is the client's error (`Err((true, _))`, Go `errInvalidAuthFile`,
/// 400).
pub(in crate::management::api) fn prepare_upload(
    state: &Management,
    name: &str,
    data: &[u8],
) -> Result<Upload, (bool, String)> {
    let cfg = state.rt.config();
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dst = std::path::absolute(cfg.auth_dir.join(&base)).unwrap_or_else(|_| cfg.auth_dir.join(&base));
    let meta = match serde_json::from_slice::<Map<String, Value>>(data) {
        Ok(m) => m,
        // Not serde's text, which can quote the document.
        Err(e) => {
            let (line, column) = (e.line(), e.column());
            let reason = format!("invalid auth file: not a JSON object, at line {line} column {column}");
            return Err((true, reason));
        }
    };
    // Loading tolerates invalid exclusion rules, so they are rejected here (Go 1a28c61e),
    // after Go's `NormalizeCredentialMetadata`, so an error names the canonical key.
    let mut canonical = meta.clone();
    credentials::normalize_metadata(&mut canonical);
    if canonical
        .get("use_siwc")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
    {
        return Err((true, "invalid auth file: use_siwc must be a boolean or null".into()));
    }
    if let (_, Some(e)) = credentials::excluded_models_from_metadata(&canonical) {
        return Err((true, format!("invalid auth file: {e}")));
    }
    let synthesized = credentials::from_document(&cfg.auth_dir, &dst, canonical.clone()).map_err(|e| {
        let detail = if e.starts_with("invalid metadata weight:") {
            format!("invalid weight in {base}: {e}")
        } else {
            e
        };
        (true, format!("invalid auth file: {detail}"))
    })?;
    // Preserve uploaded bytes when their metadata is already canonical; otherwise
    // persist canonical keys and the synthesized disabled flag.
    let provider = synthesized.as_ref().map_or("", |c| c.provider.as_str());
    let codex = codex_record(provider, &canonical);
    let uploaded: BTreeMap<String, Value> = meta.into_iter().collect();
    let mut persisted: BTreeMap<String, Value> = canonical.into_iter().collect();
    // Go's fallback auth (no synthesizer claims the file) is registered enabled.
    let disabled = synthesized.as_ref().is_some_and(|c| c.disabled);
    persisted.insert("disabled".into(), disabled.into());
    let bytes = if persisted == uploaded {
        data.to_vec()
    } else {
        serde_json::to_vec(&persisted).map_err(|e| (false, e.to_string()))?
    };
    Ok((dst, bytes, synthesized, codex))
}

/// The bytes to store for the upload `data`: a Codex login is encoded as
/// `PersistCodexAuthFile` does, without merging tokens from the previous document.
fn stored_bytes(state: &Management, name: &str, data: &[u8]) -> Result<Vec<u8>, Refusal> {
    let prepared = prepare_upload(state, name, data);
    let (_, bytes, synthesized, codex) = prepared.map_err(|(invalid, detail)| match invalid {
        true => Refusal::invalid(detail),
        false => Refusal::store(detail),
    })?;
    if !codex {
        return Ok(bytes);
    }
    let disabled = synthesized.is_some_and(|c| c.disabled);
    let mut doc = GoValue::parse(data)
        .and_then(|v| v.into_object().ok())
        .unwrap_or_default();
    doc.insert("disabled".into(), GoValue::Bool(disabled));
    credentials::normalize_document(&mut doc);
    Ok(GoValue::Object(doc).marshal())
}

#[cfg(test)]
mod tests {
    use super::super::document::hash;
    use super::super::fixtures::sqlite_management;
    use super::*;
    use axum::response::IntoResponse as _;

    async fn send(state: &Arc<Management>, name: &str, data: &'static [u8], condition: Condition) -> u16 {
        let sent = Sent::Document(name.into(), Bytes::from_static(data));
        match upload(state, sent, condition).await {
            Ok(_) => 200,
            Err(refused) => refused.into_response().status().as_u16(),
        }
    }

    #[test]
    fn upload_validation_does_not_repeat_the_credential_load_warning() {
        let (state, db, root) = sqlite_management();
        let cfg = state.rt.config();
        let name = "bad-rule.json";
        let data = br#"{"type":"claude","request-scoped-errors":[{"match":["quota"],"action":"stpo","status":429}]}"#;
        let log = tempfile::NamedTempFile::new_in(&root).unwrap();
        let writer = log.reopen().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.try_clone().unwrap())
            .finish();
        let _interest = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        tracing::subscriber::with_default(subscriber, || {
            let bytes = stored_bytes(&state, name, data).unwrap();
            let scan = credentials::scan_documents(&cfg, [(cfg.auth_dir.join(name), bytes)]);
            assert_eq!(scan.credentials.len(), 1);
        });
        let logged = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(logged.matches("ignoring invalid request-scoped error rule").count(), 1);
        assert!(logged.contains("credential=bad-rule.json") && logged.contains("index=0"));
        drop((log, state, db));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn invalid_claude_timezone_is_refused_before_storage() {
        let (state, db, root) = sqlite_management();
        let bad = br#"{"type":"claude","access_token":"fixture","timezone":"Asia/Tokoyo"}"#;
        let name = "zone.json";
        assert_eq!(send(&state, name, bad, Condition::New).await, 400);
        let (invalid, detail) = prepare_upload(&state, name, bad).unwrap_err();
        assert!(invalid && detail.contains("timezone"));
        assert!(!detail.contains("weight") && !detail.contains("Tokoyo"));
        let bad_weight = br#"{"type":"claude","weight":false}"#;
        let (_, detail) = prepare_upload(&state, name, bad_weight).unwrap_err();
        assert_eq!(
            detail,
            "invalid auth file: invalid weight in zone.json: invalid metadata weight: weight must be an integer"
        );
        assert!(db.read(&db.auth_dir().join(name)).unwrap().is_none());
        assert!(state.rt.store().get(name).is_none());
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sqlite_codex_reupload_replaces_the_old_login() {
        let (state, db, root) = sqlite_management();
        let path = db.auth_dir().join("codex.json");
        let old = br#"{"type":"codex","access_token":"access-A","refresh_token":"refresh-A","account_id":"account-A","siwc":{"token":"A"}}"#;
        db.write_files(std::slice::from_ref(&path), || {
            std::fs::write(&path, old).map_err(Into::into)
        })
        .unwrap();
        let uploaded = br#"{"type":"codex","access_token":"access-B","refresh_token":"refresh-B","account_id":"account-B","siwc":{"token":"B"},"disabled":true}"#;
        assert_eq!(send(&state, "codex.json", uploaded, Condition::New).await, 412);
        assert_eq!(db.read(&path).unwrap().unwrap(), old);
        let replace = Condition::Replace(hash(old));
        assert_eq!(send(&state, "codex.json", uploaded, replace).await, 200);
        let stored: Value = serde_json::from_slice(&db.read(&path).unwrap().unwrap()).unwrap();
        let published = state.rt.store().get("codex.json").unwrap();
        for (key, value) in [
            ("access_token", "access-B"),
            ("refresh_token", "refresh-B"),
            ("account_id", "account-B"),
        ] {
            assert_eq!(stored[key], value);
            assert_eq!(published.metadata[key], value);
        }
        assert_eq!(stored["siwc"]["token"], "B");
        assert_eq!(published.metadata["siwc"]["token"], "B");
        assert_eq!(stored["disabled"], true);
        assert!(published.disabled);
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An upload no synthesizer claims is published as Go's fallback auth and tracked for
    /// later reloads; a claimed one is published from the scan and not tracked.
    #[tokio::test]
    async fn an_unclaimed_upload_publishes_a_tracked_fallback() {
        let (state, db, root) = sqlite_management();
        let tracked = |name: &str| state.fallbacks.lock().unwrap().iter().any(|path| path.ends_with(name));
        // `credentials::from_file` claims no `gemini` document.
        let unclaimed = br#"{"type":"gemini","email":"m@example.invalid"}"#;
        assert_eq!(send(&state, "unclaimed.json", unclaimed, Condition::New).await, 200);
        assert_eq!(state.rt.store().get("unclaimed.json").unwrap().provider, "gemini");
        assert!(tracked("unclaimed.json"));
        let claimed = br#"{"type":"claude","access_token":"uploaded"}"#;
        assert_eq!(send(&state, "claimed.json", claimed, Condition::New).await, 200);
        assert_eq!(state.rt.store().get("claimed.json").unwrap().provider, "claude");
        assert!(!tracked("claimed.json"));
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn failed_sqlite_upload_never_publishes_or_reports_success() {
        let (state, db, root) = sqlite_management();
        let before = state.rt.store().get("a.json").unwrap();
        let stored = db.read(&db.auth_dir().join("a.json")).unwrap().unwrap();
        let blocked = crate::testing::block_checkpoint_install(state.config_store());
        let new = br#"{"type":"claude","access_token":"new"}"#;
        assert_eq!(
            send(&state, "a.json", new, Condition::Replace(hash(&stored))).await,
            500
        );
        let after = state.rt.store().get("a.json").unwrap();
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.metadata["access_token"], "old");
        let bytes = db.read(&db.auth_dir().join("a.json")).unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["access_token"], "old");
        assert_eq!(std::fs::read(db.auth_dir().join("a.json")).unwrap(), bytes);
        drop(blocked);
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
