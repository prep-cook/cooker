use super::sqlite_state;
use super::*;
use crate::store::held_login::{LoginRejected, login_render_error};

#[tokio::test]
async fn pending_provider_writer_restores_bytes_on_error_and_respects_cancellation() {
    let (root, state, db) = sqlite_state("provider-rollback");
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/fixtures/vertex_go.json"
    )))
    .unwrap();
    let key = fixture["import"][0]["input"].as_str().unwrap();
    let path = db
        .auth_dir()
        .join("vertex-proj-1-svc@proj-1.iam.gserviceaccount.com.json");
    let original = br#"{ "type":"vertex", "prefix":"team", "disabled":true }"#;
    db.save(&path, original).unwrap();
    std::fs::write(&path, br#"{"type":"vertex","prefix":"cache-edit","disabled":false}"#).unwrap();
    let upload = ck_provider::vertex_auth::import_upload(&db.auth_dir(), key.as_bytes(), "").unwrap();
    state.oauth.register("active", "vertex");
    let outcome = save_if_pending(
        &state,
        "active",
        "vertex",
        upload,
        |dir, mut upload, save| {
            upload.path = dir.join(upload.path.file_name().unwrap());
            let path = upload.path.clone();
            save_login(Some(&save), std::slice::from_ref(&path), || {
                upload.write().map_err(|_| "Vertex writer failed".to_owned())?;
                let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(written["prefix"], "team");
                assert_eq!(written["disabled"], true);
                assert!(written.get("service_account").is_some(), "real provider writer ran");
                Err("injected failure after provider write".to_owned())
            })
        },
        "safe save failure",
    )
    .await;
    assert!(matches!(outcome, Outcome::Failed(message) if message == "safe save failure"));
    assert_eq!(db.read(&path).unwrap().unwrap(), original);
    assert_eq!(std::fs::read(&path).unwrap(), original);

    state.oauth.register("cancelled", "vertex");
    assert!(state.oauth.cancel("cancelled"));
    let upload = ck_provider::vertex_auth::import_upload(&db.auth_dir(), key.as_bytes(), "").unwrap();
    let outcome = save_if_pending(
        &state,
        "cancelled",
        "vertex",
        upload,
        |_, upload, save| {
            let path = upload.path;
            save_login(Some(&save), std::slice::from_ref(&path), || {
                panic!("cancelled writer ran")
            })
        },
        "safe save failure",
    )
    .await;
    assert!(matches!(outcome, Outcome::Cancelled));
    assert_eq!(db.read(&path).unwrap().unwrap(), original);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn terminal_builtin_login_missing_claude_account_does_not_block_writers() {
    let (root, state, db) = sqlite_state("terminal-claude-account");
    let path = db.auth_dir().join("claude-existing.json");
    let original = br#"{"type":"claude","email":"existing@example.test","access_token":"R0","opaque":"keep"}"#;
    db.save(&path, original).unwrap();
    state.publish((*state.rt.config()).clone(), None);
    state.oauth.register("missing-account", "claude");
    let mut patch = ck_provider::credential::MetadataPatch::default();
    patch.set.insert("access_token".into(), "discarded-login".into());
    patch.set.insert("email".into(), "".into());
    let outcome = save_if_pending(
        &state,
        "missing-account",
        "claude",
        patch,
        |dir, patch, save| {
            ck_provider::claude_login::ManagedLogin::save(&dir, patch, Some(&save)).map_err(|error| exec_text(&error))
        },
        "Failed to save authentication tokens",
    )
    .await;
    assert!(
        matches!(outcome, Outcome::Failed(_)),
        "missing identity must not report success"
    );
    settle(&state, "missing-account", outcome).await;
    let session = state.oauth.get("missing-account").unwrap();
    assert!(!session.2);
    assert!(!session.1.is_empty(), "the failed login remains visible");
    assert_eq!(db.read(&path).unwrap().unwrap(), original);
    state
        .config_store()
        .import_yaml("server: {port: 8319}\n", "test", "unrelated")
        .expect("missing Claude identity must not wedge unrelated config writers");
    db.delete(&path).expect("credential deletion remains admitted");
    let repaired = br#"{"type":"claude","email":"existing@example.test","access_token":"manual-repair"}"#;
    db.save(&path, repaired).expect("credential repair remains admitted");
    db.admit_work().unwrap();
    assert_eq!(
        db.read(&path).unwrap().unwrap(),
        repaired,
        "disposed login must not replay"
    );
    assert_eq!(
        db.documents().unwrap().len(),
        1,
        "missing identity must not create another file"
    );
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn terminal_builtin_login_invalid_xai_weight_does_not_block_writers() {
    let (root, state, db) = sqlite_state("terminal-xai");
    let path = db.auth_dir().join("xai-w.json");
    // The legacy import and ordinary raw-document writer both preserve this
    // source even though synthesis rejects its metadata weight.
    let original = br#"{"type":"xai","weight":1000001,"access_token":"R0"}"#;
    db.save(&path, original).unwrap();
    state.publish((*state.rt.config()).clone(), None);
    assert!(state.rt.store().get("xai-w.json").is_none());
    state.oauth.register("invalid-weight", "xai");
    let record = ck_provider::xai_auth::LoginRecord {
        file_name: "xai-w.json".into(),
        metadata: [
            ("type".into(), ck_provider::json::GoValue::String("xai".into())),
            ("access_token".into(), ck_provider::json::GoValue::String("R2".into())),
        ]
        .into(),
        label: "private test".into(),
    };
    let outcome = save_if_pending(
        &state,
        "invalid-weight",
        "xai",
        record,
        |dir, record, save| {
            let path = dir.join(&record.file_name);
            save_login(Some(&save), &[path], || save_xai_login(&dir, record))
        },
        "Failed to save token to file",
    )
    .await;
    assert!(
        matches!(outcome, Outcome::Failed(_)),
        "validation must not report success"
    );
    settle(&state, "invalid-weight", outcome).await;
    let session = state.oauth.get("invalid-weight").unwrap();
    assert!(!session.2);
    assert!(!session.1.is_empty(), "terminal login failure is visible");
    assert_eq!(db.read(&path).unwrap().unwrap(), original);
    state
        .config_store()
        .import_yaml("server: {port: 8319}\n", "test", "unrelated")
        .expect("terminal render must not wedge unrelated config writers");
    db.delete(&path).expect("the offending source can be deleted");
    db.save(&path, br#"{"type":"xai","weight":1,"access_token":"manual-repair"}"#)
        .expect("source repair is admitted");
    db.admit_work().unwrap();
    let raw: Value = serde_json::from_slice(&db.read(&path).unwrap().unwrap()).unwrap();
    assert_eq!(raw["access_token"], "manual-repair", "disposed result never retries");
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn terminal_builtin_login_withholds_only_its_unchanged_valid_destination() {
    let (root, state, db) = sqlite_state("terminal-exact-fence");
    let path = db.auth_dir().join("xai-w.json");
    db.save(&path, br#"{"type":"xai","access_token":"old-w","weight":1}"#)
        .unwrap();
    let other = db.auth_dir().join("xai-other.json");
    db.save(&other, br#"{"type":"xai","access_token":"other"}"#).unwrap();
    state.publish((*state.rt.config()).clone(), None);
    let old = state.rt.store().get("xai-w.json").unwrap();
    let unaffected = state.rt.store().get("xai-other.json").unwrap();
    assert!(!state.rt.store().tokens_rejected(&old));
    state.oauth.register("invalid-new-weight", "xai");
    let record = ck_provider::xai_auth::LoginRecord {
        file_name: "xai-w.json".into(),
        metadata: [
            ("type".into(), ck_provider::json::GoValue::String("xai".into())),
            ("access_token".into(), ck_provider::json::GoValue::String("R2".into())),
            ("weight".into(), ck_provider::json::GoValue::Number("1000001".into())),
        ]
        .into(),
        label: "private test".into(),
    };
    let outcome = save_if_pending(
        &state,
        "invalid-new-weight",
        "xai",
        record,
        |dir, record, save| {
            let path = dir.join(&record.file_name);
            save_login(Some(&save), &[path], || save_xai_login(&dir, record))
        },
        "save failed",
    )
    .await;
    assert!(matches!(outcome, Outcome::Failed(_)));
    settle(&state, "invalid-new-weight", outcome).await;
    assert!(
        state.rt.store().tokens_rejected(&old),
        "do not re-enable superseded source"
    );
    assert!(
        !state.rt.store().tokens_rejected(&unaffected),
        "dispose provider-wide withholding"
    );
    state
        .config_store()
        .import_yaml("server: {port: 8319}\n", "test", "unrelated")
        .unwrap();
    assert!(
        state.rt.store().tokens_rejected(&old),
        "unrelated commit cannot settle exact-source fence"
    );
    db.save(&path, br#"{"type":"xai","access_token":"replacement","weight":1}"#)
        .unwrap();
    state.publish((*state.rt.config()).clone(), None);
    let adopted = state.rt.store().get("xai-w.json").unwrap();
    assert_eq!(adopted.str("access_token"), Some("replacement"));
    assert!(!state.rt.store().tokens_rejected(&adopted));
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn builtin_login_render_errors_distinguish_rejection_from_retryable_effects() {
    for error in [
        "auth filestore: invalid metadata weight: weight must not exceed 1000000",
        "invalid credential email filename",
        "claude token storage missing account information",
        "codex token storage missing account information",
        "meta token storage missing access token",
    ] {
        assert!(login_render_error(error.into()).is::<LoginRejected>(), "{error}");
    }
    for error in [
        "Permission denied",
        "No space left on device",
        "injected pre-render effect failure",
    ] {
        assert!(!login_render_error(error.into()).is::<LoginRejected>(), "{error}");
    }
}

/// Fails a login save whose writer hits retryable hydration I/O after its sources were
/// captured, and returns how often the writer has run.
async fn fail_captured_save(state: &Arc<Management>) -> Arc<std::sync::atomic::AtomicUsize> {
    state.oauth.register("captured", "codex");
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = attempts.clone();
    let outcome = save_if_pending(
        state,
        "captured",
        "codex",
        (),
        move |dir, (), save| {
            let path = dir.join("codex.json");
            let first = observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            if first {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap(); // Retryable hydration I/O after D0 capture.
            }
            save_login(Some(&save), std::slice::from_ref(&path), || {
                std::fs::write(&path, br#"{"type":"codex","access_token":"stale-held"}"#).map_err(|e| e.to_string())?;
                Ok(path.clone())
            })
        },
        "save failed",
    )
    .await;
    assert!(matches!(outcome, Outcome::Failed(_)));
    settle(state, "captured", outcome).await;
    attempts
}

/// A local upstream that answers 418 and records each request's `authorization`.
async fn recording_upstream() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let captured = sent.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let captured = captured.clone();
        async move {
            captured
                .lock()
                .unwrap()
                .push(headers.get("authorization").unwrap().to_str().unwrap().to_owned());
            (axum::http::StatusCode::IM_A_TEAPOT, "local mock received request")
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, sent, server)
}

/// Sends a non-streaming `gpt-5` Responses request from no particular caller on `credential` and
/// returns the upstream's refusal.
async fn refused_dispatch(
    rt: &crate::runtime::state::Runtime,
    credential: &ck_provider::credential::Credential,
) -> ck_provider::exec::ExecError {
    use ck_provider::codec::event::{Direction, Identity, LocalId};
    use ck_provider::codec::{Operation, RequestIngress as _};
    use ck_provider::types::{Attempt, Client, Execute as _, Request, ResponseReaders};
    let body = br#"{"model":"gpt-5","input":"private local mock"}"#;
    let identity = |direction| Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction,
    };
    let (cfg, headers) = (rt.config(), axum::http::HeaderMap::new());
    let (attempt, caller) = (
        Attempt {
            credential,
            cfg: &cfg,
            model: "gpt-5",
            headers: &headers,
            resolved_model: None,
            identity: identity(Direction::Response),
        },
        ck_provider::exec::Caller {
            principal: String::new(),
            source: "authorization",
            provider: String::new(),
        },
    );
    let store = &*rt.streams;
    let mut upload = store.create().unwrap();
    let from = identity(Direction::Request);
    let mut ingress =
        ck_translate::responses::request::Ingress::new(&mut upload, store, from, Operation::Generate, 1 << 16).unwrap();
    ingress.advance(&mut upload, body).unwrap();
    let capability = rt.executors.codex.capability(&attempt);
    let usage = Default::default();
    let mut request = Request::new(
        ingress.finish(&mut upload, &capability).unwrap(),
        Client {
            caller: &caller,
            headers: &headers,
            route: "/v1/responses",
            alt: None,
            streaming: None,
            session: None,
            execution_session: None,
            derived_session: None,
            usage: &usage,
            original: body,
        },
    );
    let response = store.create_dependent(&upload).unwrap();
    let reader = || store.reader(response.id(), 0).unwrap();
    let readers = ResponseReaders {
        producer: reader(),
        ingress: reader(),
    };
    let started = rt
        .executors
        .start(&attempt, &mut request, &mut upload, response, readers);
    started.await.err().expect("the local mock refuses every request")
}

#[tokio::test]
async fn terminal_builtin_login_captured_source_replaced_by_grant_does_not_block_writers() {
    let (root, state, db) = sqlite_state("terminal-source");
    let path = db.auth_dir().join("codex.json");
    db.save(&path, br#"{"type":"codex","access_token":"D0"}"#).unwrap();
    state.publish((*state.rt.config()).clone(), None);
    let attempts = fail_captured_save(&state).await;
    let old = state.rt.store().get("codex.json").unwrap();
    assert!(state.rt.store().tokens_rejected(&old));
    let (base, sent, server) = recording_upstream().await;
    let d1 = serde_json::to_vec(&serde_json::json!({
        "type":"codex","access_token":"D1","opaque":"competing-SIWC","base_url":base
    }))
    .unwrap();
    // The same already-in-flight SIWC preservation admission bypasses queue
    // draining, but not canonical source/version checks in its real adapter.
    db.granted_command().unwrap().save_checked(&path, &d1, None).unwrap();
    db.admit_work()
        .expect("captured D0 conflict must be disposed, not requeued forever");
    assert_eq!(db.read(&path).unwrap().unwrap(), d1);
    state
        .config_store()
        .import_yaml("server: {port: 8319}\n", "test", "unrelated")
        .unwrap();
    state.publish((*state.rt.config()).clone(), None);
    let adopted = state.rt.store().get("codex.json").unwrap();
    assert_eq!(adopted.str("access_token"), Some("D1"));
    assert!(
        !state.rt.store().tokens_rejected(&adopted),
        "D1 dispatch admission is not withheld by disposed D0"
    );
    let lease = crate::testing::select(&state.rt.control, state.rt.store(), "codex", "gpt-5", &[])
        .expect("D1 receives a real dispatch lease");
    assert_eq!(lease.credential().id, "codex.json");
    assert_eq!(lease.credential().str("access_token"), Some("D1"));
    let mut local = (**lease.credential()).clone();
    // Executor endpoints are attributes, not source metadata.
    local.attributes.insert("base_url".into(), base.clone());
    local.attributes.insert("proxy_url".into(), "direct".into());
    assert!(base.starts_with("http://127.0.0.1:"));
    let error = refused_dispatch(&state.rt, &local).await;
    assert_eq!(
        error.status,
        418,
        "local dispatch error: {}",
        String::from_utf8_lossy(&error.body)
    );
    assert_eq!(
        *sent.lock().unwrap(),
        ["Bearer D1"],
        "only D1 reaches the local upstream"
    );
    drop(lease);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    db.admit_work().unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Dispatch preparation may canonically normalize disabled:false. It must
    // retain D1 and the competing grant's fields, never the disposed result.
    let after_dispatch: Value = serde_json::from_slice(&db.read(&path).unwrap().unwrap()).unwrap();
    assert_eq!(after_dispatch["access_token"], "D1");
    assert_eq!(after_dispatch["opaque"], "competing-SIWC");
    let session = state.oauth.get("captured").unwrap();
    assert!(!session.2);
    assert!(!session.1.is_empty());
    // Dropping a dispatch lease can queue credential persistence after the response.
    tokio::time::timeout(std::time::Duration::from_secs(60), state.rt.clone().finish_shutdown())
        .await
        .expect("dispatch persistence finishes before directory cleanup")
        .unwrap();
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}
