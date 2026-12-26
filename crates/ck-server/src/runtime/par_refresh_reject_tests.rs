//! A refused refresh token blocks exactly the tokens it was sent for, and grants spent
//! while publication is blocked are kept.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::TimeDelta;
use ck_data_control::select::{Failure, Outcome};
use ck_provider::credential::{Credential, MetadataPatch};
use ck_provider::exec::{ExecError, FailureScope};
use serde_json::{Value, json};

use super::par_refresh_harness::*;
use crate::runtime::credential_store::RefreshFence;
use crate::store::config_store::ConfigurationChange;
use crate::store::credential_store::CredentialDb;

const ID: &str = "claude.json";

fn file(access: &str) -> Value {
    claude_file(access, "claude-ref-A", TimeDelta::hours(1))
}

async fn refusing(permits: usize) -> Disk {
    let f = Disk::gated(&[(ID, &file("sk-ant-oat-old-fake"))], permits).await;
    f.mock.refuse.store(true, Ordering::SeqCst);
    f
}

fn calls(f: &Disk) -> usize {
    f.mock.calls.load(Ordering::SeqCst)
}

fn rejected(f: &Disk) -> bool {
    f.rt.store.tokens_rejected(&f.current(ID))
}

fn unauthorized(f: &Disk, credential: &Arc<Credential>) {
    f.rt.store.record_result(
        credential,
        &Outcome::Failure(Failure {
            go_status: 401,
            action: ck_quota::upstream::Action {
                cooldown: true,
                ..Default::default()
            },
            ..Default::default()
        }),
        || {},
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_grant_after_a_401_blocks_the_credential_until_its_tokens_change() {
    let f = refusing(1000).await;
    let refused = f.current(ID);
    let both = [0, 1].map(|_| {
        let (rt, refused) = (f.rt.clone(), refused.clone());
        tokio::spawn(async move { after_401(&rt, &refused).await })
    });
    for job in both {
        assert!(joined(job).await.is_none());
    }
    assert_eq!(calls(&f), 1, "one token request for both 401s");
    assert!(rejected(&f));
    assert!(!f.rt.store.can_dispatch(&f.current(ID)), "no longer dispatched");
    assert_eq!(prepare(&f.rt, ID).await.unwrap_err().status, 401);
    assert_eq!(calls(&f), 1);
    // Deleted, then imported again with the same tokens: a new credential.
    let path = f.dir.join(ID);
    let bytes = f.backend.read(&path).unwrap().unwrap();
    f.backend.delete(&path).unwrap();
    f.reload();
    assert!(f.rt.store.get(ID).is_none());
    f.backend.save(&path, &bytes).unwrap();
    f.reload();
    assert!(!rejected(&f), "a re-import inherited the rejection");
    assert!(after_401(&f.rt, &f.current(ID)).await.is_none());
    assert!(rejected(&f));
    f.save(ID, &file("sk-ant-oat-newer-fake"));
    f.reload();
    assert!(!rejected(&f), "new tokens are not blocked");
    assert!(f.rt.store.can_dispatch(&f.current(ID)));
}

/// A due refresh refused for a cause that only a person can end is not sent again until the
/// login is enabled again or refreshed by hand, with or without an access token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_refusal_that_needs_a_person_stops_the_refresh() {
    let expired = r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#;
    let held = r#"{"error":"invalid_grant","error_description":"account_on_hold"}"#;
    for (access, body, message) in [
        ("sk-ant-oat-old-fake", expired, "unauthorized (refresh token invalid)"),
        ("sk-ant-oat-old-fake", held, "unauthorized (account on hold)"),
        ("", expired, "unauthorized (refresh token invalid)"),
    ] {
        let document = claude_file(access, "claude-ref-A", -TimeDelta::minutes(1));
        let f = Disk::gated(&[(ID, &document)], 1000).await;
        f.mock.refuse.store(true, Ordering::SeqCst);
        *f.mock.refusal.lock().unwrap() = body;
        assert!(prepare(&f.rt, ID).await.is_err());
        assert_eq!(f.rt.store.rejection(&f.current(ID)), Some(message));
        assert_eq!(prepare(&f.rt, ID).await.unwrap_err().status, 401);
        assert_eq!(calls(&f), 1, "sent again");
        assert!(f.rt.refresh_credential(ID).await.is_err());
        assert_eq!(calls(&f), 2, "not sent by hand");
        let mut off = document.clone();
        off["disabled"] = true.into();
        for next in [off, document] {
            f.save(ID, &next);
            f.reload();
        }
        assert!(!rejected(&f), "enabled again, still blocked");
    }
}

/// Only a Claude login is tried again for being enabled again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabling_a_codex_login_again_keeps_its_refusal() {
    let (days, later) = (TimeDelta::days(5), TimeDelta::days(30));
    let document = codex_file(("keep", later), ("A", "oaiapp_x", days));
    let f = Disk::gated(&[("codex.json", &document)], 1000).await;
    f.mock.refuse.store(true, Ordering::SeqCst);
    assert!(after_401(&f.rt, &f.current("codex.json")).await.is_none());
    assert!(f.rt.store.tokens_rejected(&f.current("codex.json")));
    let mut off = document.clone();
    off["disabled"] = true.into();
    for next in [off, document] {
        f.save("codex.json", &next);
        f.reload();
    }
    assert!(!f.current("codex.json").disabled);
    assert!(f.rt.store.tokens_rejected(&f.current("codex.json")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshes_queued_behind_a_refused_one_send_nothing() {
    let f = refusing(0).await;
    let credential = f.current(ID);
    let first = tokio::spawn({
        let (rt, c) = (f.rt.clone(), credential.clone());
        async move { after_401(&rt, &c).await }
    });
    f.granted().await;
    let queued = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, ID).await }
    });
    f.rt.start_auto_refresh();
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.mock.gate.add_permits(3);
    assert!(joined(first).await.is_none());
    assert_eq!(joined(queued).await.unwrap_err().status, 401);
    tokio::time::timeout(WAIT, f.rt.clone().finish_shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls(&f), 1, "a queued refresh sent another exchange");
    assert!(rejected(&f));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_401_refresh_records_the_rejection() {
    let (days, later) = (TimeDelta::days(5), TimeDelta::days(30));
    let f = Disk::gated(
        &[("codex.json", &codex_file(("keep", later), ("A", "oaiapp_x", days)))],
        1000,
    )
    .await;
    f.mock.refuse.store(true, Ordering::SeqCst);
    f.rt.start_auto_refresh();
    unauthorized(&f, &f.current("codex.json"));
    f.granted().await;
    tokio::time::timeout(WAIT, async {
        while !f.rt.store.tokens_rejected(&f.current("codex.json")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the scheduled 401 refresh recorded nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_refusal_never_blocks_a_reimported_credential() {
    let f = refusing(0).await;
    let job = tokio::spawn({
        let (rt, c) = (f.rt.clone(), f.current(ID));
        async move { after_401(&rt, &c).await }
    });
    f.granted().await;
    let path = f.dir.join(ID);
    let bytes = f.backend.read(&path).unwrap().unwrap();
    f.backend.delete(&path).unwrap();
    f.reload();
    assert!(f.rt.store.get(ID).is_none());
    f.backend.save(&path, &bytes).unwrap();
    f.reload();
    f.mock.gate.add_permits(1);
    assert!(joined(job).await.is_none());
    assert_eq!(calls(&f), 1);
    assert!(!rejected(&f), "the old registration's refusal blocked the import");
    assert!(f.rt.store.can_dispatch(&f.current(ID)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_rejection_never_blocks_or_unblocks_rotated_tokens() {
    let f = refusing(1000).await;
    let error = |body: &str| ExecError::local(400, FailureScope::Request, body.to_owned());
    let invalid = error(INVALID_GRANT);
    let reject = |c: &Credential, e: &ExecError| {
        let registration = f.rt.store.get_registered(ID).unwrap().1.registration;
        f.rt.store.reject_refused(c, registration, e)
    };
    let a = f.current(ID);
    assert!(!reject(&a, &error(r#"{"error":"server_error"}"#)), "not invalid_grant");
    f.save(ID, &file("sk-ant-oat-b-fake"));
    f.reload();
    let b = f.current(ID);
    assert!(!reject(&a, &invalid));
    assert!(!rejected(&f), "a stale failure blocked the new tokens");
    assert!(reject(&b, &invalid));
    assert!(!reject(&a, &invalid));
    assert!(rejected(&f), "a stale failure lifted the new tokens' rejection");
    f.save(ID, &file(" "));
    f.reload();
    let empty = f.current(ID);
    assert!(!reject(&empty, &invalid), "empty access token");
    assert!(!rejected(&f));
}

/// Two grants are spent while the snapshot cannot be published: both new refresh tokens
/// are kept, no third grant is spent, and recovery adopts without spending again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_publication_preserves_inflight_grants_without_admitting_old_tokens() {
    let names = ["a.json", "b.json", "c.json"];
    let minute_ago = -TimeDelta::minutes(1);
    let mut old = codex_file(("R0", minute_ago), ("keep", "oaiapp_x", TimeDelta::days(2)));
    old["use_siwc"] = false.into();
    old["opaque"] = json!({"retained": [1, 2, 3]});
    let claude = claude_file("sk-ant-oat-old-fake", "claude-ref-A", minute_ago);
    for (file, rotated) in [(old, "outer-ref-refreshed"), (claude, "claude-ref-refreshed")] {
        // Each account has its own refresh token: one token shares one exchange.
        let documents = names.map(|name| {
            let mut document = file.clone();
            document["refresh_token"] = format!("ref-{name}").into();
            document
        });
        let files: Vec<_> = names.iter().copied().zip(&documents).collect();
        let f = Disk::gated(&files, 0).await;
        f.database
            .import_yaml("server: {port: 8317}\n", "fixture", "initial")
            .unwrap();
        let mut jobs = tokio::task::JoinSet::new();
        for name in ["a.json", "b.json"] {
            let rt = f.rt.clone();
            jobs.spawn(async move { prepare(&rt, name).await });
        }
        tokio::time::timeout(WAIT, async {
            while calls(&f) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both grants arrive");
        let blocked = crate::testing::block_publication(f.database.path().unwrap());
        for _ in 0..2 {
            f.mock.gate.add_permits(1);
            assert!(jobs.join_next().await.unwrap().unwrap().is_err());
        }
        assert!(prepare(&f.rt, "c.json").await.is_err());
        assert_eq!(calls(&f), 2, "no new grant starts while recovery is pending");
        for name in ["a.json", "b.json"] {
            assert!(f.rt.store.tokens_rejected(&f.current(name)), "{name}");
            assert!(!f.rt.store.can_dispatch(&f.current(name)), "{name}");
        }
        assert!(f.rt.store.can_dispatch(&f.current("c.json")));
        drop(blocked);
        f.database
            .import_yaml("server: {port: 8318}\n", "fixture", "resolved")
            .unwrap();
        let old_a = f.current("a.json");
        let mut stale = MetadataPatch::default();
        stale.set.insert("label".into(), "must not erase R1".into());
        assert!(f.rt.store.apply_patch("a.json", old_a.revision, &stale).is_err());
        let document = serde_json::to_vec(&old_a.metadata).unwrap();
        let next = Some(old_a.as_ref().clone());
        let replaced =
            f.rt.store
                .replace_file_backed("a.json", old_a.revision, &document, next);
        assert!(replaced.is_err(), "a stale document replaced a retained grant");
        for name in ["a.json", "b.json"] {
            let admitted = prepare(&f.rt, name).await.unwrap();
            assert_eq!(admitted.str("refresh_token"), Some(rotated));
            assert!(!f.rt.store.tokens_rejected(&admitted));
            let bytes = f.backend.read(&f.dir.join(name)).unwrap().unwrap();
            let doc: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(doc["refresh_token"], rotated);
            assert_eq!(doc["opaque"], file["opaque"]);
        }
        assert_eq!(calls(&f), 2, "recovery adopts rather than spending again");
        tokio::time::timeout(WAIT, f.rt.clone().finish_shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_reopens_cold(&f, rotated, &file["opaque"]);
    }
}

/// A copy of the database, opened by nothing else, holds the recovered grants.
fn assert_reopens_cold(f: &Disk, rotated: &str, opaque: &Value) {
    let live = f.database.path().unwrap();
    let copy = live.with_file_name("copy.db");
    std::fs::copy(live, &copy).unwrap();
    let cold = Arc::new(crate::testing::config_store(&copy).unwrap());
    let recovered = CredentialDb::initialize(cold.clone()).unwrap();
    assert_eq!(cold.load().unwrap().config.port, 8318);
    for name in ["a.json", "b.json"] {
        let bytes = recovered.read(&recovered.auth_dir().join(name)).unwrap().unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["refresh_token"], rotated);
        assert_eq!(&doc["opaque"], opaque);
    }
}

/// A grant that returns after publication was blocked and recovered commits without
/// deadlocking in the management projection, and the blocked event is delivered once.
#[test]
fn a_returning_grant_commits_through_the_management_projection() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let original = json!({"type": "claude", "access_token": "old", "refresh_token": "R0"});
    let f = runtime.block_on(Disk::new(&[(ID, &original)]));
    // The runtime as the server builds it, over the database's own configuration.
    let mut cfg = f.database.load().unwrap().config;
    cfg.auth_dir = f.backend.auth_dir();
    let scanned = f.backend.scan(&cfg).unwrap();
    let rt = crate::testing::runtime_new(cfg, scanned.credentials, f.backend.clone());
    rt.store.note_loaded(&scanned.read);
    let management = crate::management::api::Management::new(rt.clone(), f.database.clone());
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let subscription = f
        .database
        .subscribe_configuration(move |view| {
            if view.change == ConfigurationChange::Committed {
                observed.lock().unwrap().push(view.revision);
            }
            Ok(())
        })
        .unwrap();
    let (original, registered) = rt.store.get_registered(ID).unwrap();
    let blocked = crate::testing::block_publication(f.database.path().unwrap());
    let unrelated = f
        .database
        .import_yaml("server: {port: 8318}\n", "test", "original-event");
    assert!(unrelated.is_err());
    assert!(events.lock().unwrap().is_empty());
    drop(blocked);
    let (done_tx, done) = std::sync::mpsc::channel();
    let store = rt.store.clone();
    std::thread::spawn(move || {
        let set = json!({"access_token": "returned", "refresh_token": "R2"});
        let patch = MetadataPatch {
            set: serde_json::from_value(set).unwrap(),
            remove: Vec::new(),
        };
        let fence = RefreshFence { registered };
        let result = store.apply_refresh(&original.id, original.revision, fence, &patch, |_| {}, |_| true);
        done_tx.send(result.map(|_| ()).map_err(|e| format!("{e:?}"))).unwrap();
    });
    let committed = done.recv_timeout(WAIT).expect("the returning grant must not deadlock");
    assert_eq!(committed, Ok(()));
    let bytes = f.backend.read(&f.dir.join(ID)).unwrap().unwrap();
    let raw: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(raw["refresh_token"], "R2");
    assert_eq!(rt.store.get(ID).unwrap().str("refresh_token"), Some("R2"));
    f.backend.admit_work().unwrap();
    assert_eq!(*events.lock().unwrap(), vec![f.database.load().unwrap().rev]);
    drop((subscription, management));
}
