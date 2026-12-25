//! A deleted, disabled or replaced credential is not brought back by a refresh.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use ck_config::Config;
use ck_provider::codex_siwc_bind::lock_file;
use ck_provider::credential::{Credential, MetadataPatch};
use ck_provider::exec::FailureScope;
use serde_json::{Value, json};

use super::par_refresh_harness::*;
use crate::runtime::credential_store::refresh::lock_waited;

fn soon() -> Value {
    codex_file(("keep", TimeDelta::days(5)), ("A", "oaiapp_x", TimeDelta::minutes(1)))
}

fn edit(f: &Disk, value: Value) -> Arc<Credential> {
    let mut patch = MetadataPatch::default();
    for (k, v) in value.as_object().unwrap() {
        patch.set.insert(k.clone(), v.clone());
    }
    let revision = f.current("codex.json").revision;
    f.rt.store.apply_patch("codex.json", revision, &patch).unwrap()
}

fn spawn_prepare(f: &Disk) -> tokio::task::JoinHandle<Result<Arc<Credential>, ck_provider::exec::ExecError>> {
    let rt = f.rt.clone();
    tokio::spawn(async move { prepare(&rt, "codex.json").await })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparation_waiter_observes_deletion() {
    let file = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(1));
    let f = Disk::new(&[("claude.json", &file)]).await;
    let guard = f.rt.store.prepare_lock("claude.json").lock_owned().await;
    let worker = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, "claude.json").await }
    });
    tokio::task::yield_now().await;
    assert!(!worker.is_finished());
    f.rt.store.reconcile(Vec::new());
    drop(guard);
    let error = joined(worker).await.unwrap_err();
    assert_eq!(error.scope, FailureScope::Credential);
    assert!(f.rt.store.snapshot().is_empty());
    assert_eq!(f.grants(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_fails_when_its_document_is_deleted_while_it_waits_for_the_lock() {
    let f = Disk::new(&[("codex.json", &soon())]).await;
    let path = f.dir.join("codex.json");
    let lock = lock_file(&path).unwrap();
    let refresh = spawn_prepare(&f);
    lock_waited(&path).await;
    f.backend.delete(&path).unwrap();
    drop(lock);
    let result = joined(refresh).await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(f.grants(), []);
    assert!(f.backend.read(&path).unwrap().is_none(), "the document came back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_never_revives_a_credential_deleted_while_its_grant_runs() {
    let claude = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(1));
    for (name, file) in [("codex.json", soon()), ("claude.json", claude)] {
        let f = Disk::gated(&[(name, &file)], 0).await;
        let path = f.dir.join(name);
        let refresh = tokio::spawn({
            let rt = f.rt.clone();
            async move { prepare(&rt, name).await }
        });
        f.granted().await;
        f.backend.delete(&path).unwrap();
        f.reload();
        assert!(f.rt.store.get(name).is_none());
        f.mock.gate.add_permits(1);
        let result = joined(refresh).await;
        assert!(result.is_err(), "{name}: {result:?}");
        assert!(f.rt.store.get(name).is_none(), "{name} was brought back");
        assert!(f.backend.read(&path).unwrap().is_none(), "{name} document came back");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_keeps_a_disabled_flag_it_finds_in_the_file() {
    let f = Disk::new(&[("codex.json", &soon())]).await;
    let mut disk_b = codex_file(("keep", TimeDelta::days(5)), ("B", "oaiapp_x", TimeDelta::minutes(1)));
    disk_b["disabled"] = true.into();
    f.save("codex.json", &disk_b);
    let refreshed = prepare(&f.rt, "codex.json").await.unwrap();
    assert_eq!(f.grants(), [("siwc", "siwc-ref-B".to_owned(), "oaiapp_x".to_owned())]);
    assert!(refreshed.disabled);
    assert_eq!(
        f.tokens("codex.json", &["/disabled", "/siwc/access_token"]),
        [Value::Bool(true), Value::from("siwc-access-refreshed")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_is_discarded_when_the_credential_was_replaced_meanwhile() {
    let f = Disk::gated(&[("codex.json", &soon())], 0).await;
    let refresh = spawn_prepare(&f);
    f.granted().await;
    let other = codex_file(("keep", TimeDelta::days(5)), ("D", "oaiapp_x", TimeDelta::days(5)));
    let replaced = edit(&f, json!({"siwc": other["siwc"]}));
    f.mock.gate.add_permits(1);
    let answered = joined(refresh).await.unwrap();
    assert_eq!(f.grants(), [("siwc", "siwc-ref-A".to_owned(), "oaiapp_x".to_owned())]);
    assert_eq!(answered.revision, replaced.revision);
    assert_eq!(f.current("codex.json").revision, replaced.revision);
    assert_eq!(f.current("codex.json").metadata["siwc"]["refresh_token"], "siwc-ref-D");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_is_discarded_when_the_credential_version_moved_meanwhile() {
    let mut file = codex_file(("A", TimeDelta::minutes(1)), ("keep", "oaiapp_x", TimeDelta::days(5)));
    file["use_siwc"] = false.into();
    file["account_id"] = "acct-A".into();
    let f = Disk::gated(&[("codex.json", &file)], 0).await;
    let refresh = spawn_prepare(&f);
    f.granted().await;
    edit(&f, json!({"access_token": "outer-B", "account_id": "acct-X"}));
    let edited = edit(&f, json!({"access_token": "outer-A"}));
    f.mock.gate.add_permits(1);
    let answered = joined(refresh).await.unwrap();
    assert_eq!(f.grants().len(), 1);
    assert_eq!(answered.revision, edited.revision);
    assert_eq!(f.current("codex.json").revision, edited.revision);
    assert_eq!(f.current("codex.json").str("account_id"), Some("acct-X"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_is_admitted_over_tokens_put_back_meanwhile() {
    let file = soon();
    let f = Disk::gated(&[("codex.json", &file)], 0).await;
    let refresh = spawn_prepare(&f);
    f.granted().await;
    let version = || f.rt.store.get_registered("codex.json").unwrap().1.credential_version;
    let started = version();
    let other = codex_file(("keep", TimeDelta::days(5)), ("D", "oaiapp_x", TimeDelta::days(5)));
    edit(&f, json!({"siwc": other["siwc"]}));
    edit(&f, json!({"siwc": file["siwc"]}));
    assert_ne!(version(), started, "the put-back moved the credential version");
    f.mock.gate.add_permits(1);
    let answered = joined(refresh).await.unwrap();
    assert_eq!(answered.metadata["siwc"]["access_token"], "siwc-access-refreshed");
    assert_eq!(
        f.tokens("codex.json", &["/siwc/access_token", "/siwc/refresh_token"]),
        ["siwc-access-refreshed", "siwc-ref-refreshed"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_writes_its_tokens_when_the_id_was_registered_again_meanwhile() {
    let mut file = soon();
    file["request-retry"] = 2.into();
    let f = Disk::gated(&[("codex.json", &file)], 0).await;
    let path = f.dir.join("codex.json");
    let refresh = spawn_prepare(&f);
    f.granted().await;
    std::fs::remove_file(&path).unwrap();
    f.save("codex.json", &file);
    f.rt.store.reconcile(vec![]);
    f.reload();
    f.mock.gate.add_permits(1);
    let answered = joined(refresh).await;
    assert!(answered.is_err(), "{answered:?}");
    let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(disk["siwc"]["refresh_token"], "siwc-ref-refreshed");
    assert_eq!(
        (&disk["request-retry"], &disk["request_retry"]),
        (&2.into(), &Value::Null)
    );
    assert_eq!(f.current("codex.json").metadata["siwc"]["refresh_token"], "siwc-ref-A");
    f.reload();
    assert_eq!(
        f.current("codex.json").metadata["siwc"]["refresh_token"],
        "siwc-ref-refreshed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_fails_when_its_file_is_emptied_while_the_grant_runs() {
    let f = Disk::gated(&[("codex.json", &soon())], 0).await;
    let path = f.dir.join("codex.json");
    let refresh = spawn_prepare(&f);
    f.granted().await;
    f.backend.save(&path, b"{}").unwrap();
    f.mock.gate.add_permits(1);
    let answered = joined(refresh).await;
    assert!(answered.is_err(), "{answered:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    assert_eq!(f.current("codex.json").metadata["siwc"]["refresh_token"], "siwc-ref-A");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_routes_through_the_proxy_of_the_file_it_adopted() {
    let (days, hour) = (TimeDelta::days(5), TimeDelta::hours(1));
    let mut file = codex_file(("keep", days), ("A", "oaiapp_x", hour));
    file["proxy_url"] = "http://127.0.0.1:9/".into();
    let f = Disk::new(&[("codex.json", &file)]).await;
    let route = || ck_provider::proxy::Proxy::effective_url(&f.current("codex.json"), &f.rt.config());
    assert_eq!(route(), "http://127.0.0.1:9/");
    for (version, proxy) in [("B", Some("http://127.0.0.1:8/")), ("C", None)] {
        let mut rotated = codex_file(("keep", days), (version, "oaiapp_x", hour));
        if let Some(proxy) = proxy {
            rotated["proxy_url"] = proxy.into();
        }
        f.save("codex.json", &rotated);
        assert!(after_401(&f.rt, &f.current("codex.json")).await.is_some());
        assert_eq!(route(), proxy.unwrap_or(""), "version {version}");
    }
    assert_eq!(f.grants(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_in_flight_refresh_keeps_the_configuration_it_was_given() {
    let f = Disk::new(&[("codex.json", &soon())]).await;
    let given = f.rt.config();
    let held = f.rt.store.prepare_lock("codex.json").lock_owned().await;
    let refresh = tokio::spawn({
        let (rt, given) = (f.rt.clone(), given.clone());
        async move {
            rt.prepare_credential_with("codex.json", &given, None, false, None, None)
                .await
                .map(|admission| admission.credential())
        }
    });
    let mut ambient = Config::parse("requests:\n  proxy-url: http://127.0.0.1:9/\n").unwrap();
    ambient.auth_dir = given.auth_dir.clone();
    assert!(f.rt.publish_config(ambient));
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(held);
    let refreshed = joined(refresh).await;
    assert!(refreshed.is_ok(), "{refreshed:?}");
    assert!(!f.grants().is_empty(), "the token endpoint was reached directly");
}
