//! Explicit renewal through the authenticated router, with only loopback upstreams.

use std::time::Duration;

use ck_provider::credential::MetadataPatch;
use ck_provider::oauth::OAuth;

use super::*;
use crate::flow::{Reply, StreamUpstream};

const ROUTE: &str = "/admin/v0/credentials/a.json/refresh";
const ACCESS_ONLY: &str = r#"{"type":"claude","email":"test@example.invalid","access_token":"sk-ant-oat-test"}"#;
const UNSUPPORTED: &str = r#"{"type":"example","access_token":"fake-a","refresh_token":"fake-original"}"#;
const RENEWABLE: &str = r#"{"type":"claude","access_token":"fake-first","refresh_token":"fake-original"}"#;
const GRANT: &str = r#"{"access_token":"fake-second","refresh_token":"fake-rotated","expires_in":36000}"#;
const PROFILE: &str = r#"{"account":{"uuid":"fake-account"}}"#;

fn fixture(up: &StreamUpstream, document: &str) -> Served {
    let store = Arc::new(ConfigStore::memory_with("config-version: 8\n"));
    let mut exec = executors();
    let base = up.url();
    let oauth = OAuth::with_endpoints(
        wreq::Client::builder().no_proxy().build().unwrap(),
        &format!("{base}/token"),
        &format!("{base}/profile"),
        &format!("{base}/roles"),
    );
    exec.claude = exec.claude.with_oauth(oauth);
    let rt = crate::testing::management_runtime(store.load().unwrap().config, vec![], exec);
    let server = served_on(rt, store, KEY, "http://127.0.0.1:1/latest", false);
    let db = server.state.rt.store().credential_backend();
    db.save(&db.auth_dir().join("a.json"), document.as_bytes()).unwrap();
    server.state.reconcile_credentials(None);
    server
}

pub(in crate::management::api::v0::tests) async fn renewal_example(succeed: bool) -> Served {
    let replies = if succeed {
        [Reply::json(GRANT), Reply::json(PROFILE)].to_vec()
    } else {
        vec![Reply::status(400, "application/json", r#"{"error":"invalid_grant"}"#)]
    };
    let up = StreamUpstream::start(replies).await;
    let mut server = fixture(&up, RENEWABLE);
    server.app = server.app.layer(axum::Extension(Arc::new(up)));
    server
}

#[tokio::test]
async fn renewal_without_a_grant_returns_conflict_without_upstream() {
    let up = StreamUpstream::start([]).await;
    for document in [ACCESS_ONLY, UNSUPPORTED] {
        let server = fixture(&up, document);
        let (status, _, body) = send(&server, ("POST", ROUTE), &[], "").await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["errors"][0]["code"], "not_renewable");
        assert!(body["errors"][0]["detail"].as_str().unwrap().contains("Sign in again"));
        assert_eq!(stored(&server)[0].as_deref(), Some(document.as_bytes()));
        assert_eq!(up.requests(), 0);
    }
}

#[tokio::test]
async fn renewal_saves_new_tokens_and_returns_ok() {
    let up = StreamUpstream::start([Reply::json(GRANT), Reply::json(PROFILE)]).await;
    let server = fixture(&up, RENEWABLE);
    let (status, headers, body) = send(&server, ("POST", ROUTE), &[], "").await;
    assert_eq!(status, 200, "{body}");
    let saved = String::from_utf8(stored(&server)[0].clone().unwrap()).unwrap();
    let document: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(document["refresh_token"], "fake-rotated");
    assert!(!body.to_string().contains("fake-rotated"));
    assert_eq!(headers["etag"], format!("\"{}\"", hash_of(&saved)));
    assert_eq!(up.captured()[0].path, "/token");
}

#[tokio::test]
async fn renewal_discarded_after_a_concurrent_edit_still_returns_ok() {
    let release = Arc::new(tokio::sync::Notify::new());
    let up = StreamUpstream::start([Reply::json(GRANT).pause_reply(release.clone()), Reply::json(PROFILE)]).await;
    let server = fixture(&up, RENEWABLE);
    let edit = async {
        tokio::time::timeout(Duration::from_secs(5), up.received(0))
            .await
            .unwrap();
        let rt = server.state.rt.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let store = rt.store();
            let current = store.get("a.json").unwrap();
            let patch = MetadataPatch {
                set: [("refresh_token".into(), json!("fake-concurrent"))]
                    .into_iter()
                    .collect(),
                remove: Vec::new(),
            };
            store.apply_patch(&current.id, current.revision, &patch).unwrap();
        });
        saved.await.unwrap();
        let document = stored(&server)[0].clone().unwrap();
        release.notify_one();
        document
    };
    let ((status, headers, body), document) = tokio::join!(send(&server, ("POST", ROUTE), &[], ""), edit);
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored(&server)[0].as_deref(), Some(document.as_slice()));
    let hash = hash_of(std::str::from_utf8(&document).unwrap());
    assert_eq!(headers["etag"], format!("\"{hash}\""));
}

/// Another writer edits the credential as soon as a write has published it, before that write
/// answers. The answer is still what the write itself stored.
#[tokio::test]
async fn a_write_answers_with_what_it_stored() {
    for (method, path, body) in [
        ("PATCH", ONE, r#"{"priority":3}"#),
        ("PATCH", ONE, r#"{"disabled":true}"#),
        ("POST", "/admin/v0/credentials/a.json/refresh", ""),
    ] {
        let served = if method == "POST" {
            renewal_example(true).await
        } else {
            seeded(KEY)
        };
        let state = served.state.clone();
        let mut published = state.rt.store().subscribe();
        let later = tokio::spawn(async move {
            published.changed().await.unwrap();
            let store = state.rt.store();
            let current = store.get("a.json").unwrap();
            let db = store.credential_backend();
            let stored = db.read(&db.auth_dir().join("a.json")).unwrap().unwrap();
            let mut edit = ck_provider::credential::MetadataPatch::default();
            edit.set.insert("note".into(), "later".into());
            store.apply_patch("a.json", current.revision, &edit).unwrap();
            format!("{:x}", Sha256::digest(stored))
        });
        // The other writer wakes first.
        let request = tokio::spawn(async move {
            let own = format!("\"{}\"", hash_of(A));
            send(&served, (method, path), &[("if-match", &own)], body).await
        });
        let (status, headers, answer) = request.await.unwrap();
        let hash = tokio::time::timeout(Duration::from_secs(5), later)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((status, &answer["note"]), (200, &Value::Null), "{method} {body}");
        assert_eq!(answer["document_hash"], json!(hash), "{method} {body}");
        assert_eq!(headers[header::ETAG], format!("\"{hash}\""), "{method} {body}");
    }
}
