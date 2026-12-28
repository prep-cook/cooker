//! A refreshed token is never lost or overwritten, and a file another process rotated
//! is adopted.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use ck_provider::codex_oauth::CLIENT_ID;
use ck_provider::codex_siwc_bind::lock_file;
use ck_provider::credential::MetadataPatch;
use serde_json::{Value, json};

use super::par_refresh_harness::*;
use crate::runtime::credential_store::refresh::lock_waited;
use crate::runtime::credential_store::stall_next_write;

fn patch(edit: &Value) -> MetadataPatch {
    let mut patch = MetadataPatch::default();
    for (k, v) in edit.as_object().unwrap() {
        patch.set.insert(k.clone(), v.clone());
    }
    patch
}

fn edit(disk: &Disk, name: &str, value: Value) -> Arc<ck_provider::credential::Credential> {
    let revision = disk.current(name).revision;
    disk.rt.store.apply_patch(name, revision, &patch(&value)).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_in_flight_refresh_does_not_overwrite_newer_credentials() {
    let codex = json!({"type": "codex", "access_token": "outer", "refresh_token": "outer-rt", "plan_type": "free"});
    let claude = claude_file("outer", "outer-rt", TimeDelta::hours(1));
    for (name, file, rotated) in [
        ("codex.json", codex, ("outer-access-refreshed", "outer-ref-refreshed")),
        ("claude.json", claude, ("sk-ant-oat-new-fake", "claude-ref-refreshed")),
    ] {
        for (change, want) in [
            (
                json!({"access_token": "saved", "refresh_token": "saved-rt"}),
                (("saved", "saved-rt"), Value::Null),
            ),
            (json!({"note": "kept"}), (rotated, json!("kept"))),
        ] {
            let f = Disk::gated(&[(name, &file)], 0).await;
            let refresh = tokio::spawn({
                let rt = f.rt.clone();
                async move { rt.refresh_credential(name).await }
            });
            f.granted().await;
            edit(&f, name, change.clone());
            f.mock.gate.add_permits(1);
            let (answered, _) = joined(refresh).await.expect("the refresh answers");
            let got = f.tokens(name, &["/access_token", "/refresh_token", "/note"]);
            assert_eq!(got, [json!(want.0.0), json!(want.0.1), want.1], "{name} {change}");
            assert_eq!(answered.str("refresh_token"), Some(want.0.1), "{name} {change}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_refresh_holds_the_preparation_lock_through_its_commit() {
    let file = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(1));
    let f = Disk::gated(&[("claude.json", &file)], 0).await;
    let refresh = tokio::spawn({
        let rt = f.rt.clone();
        async move { rt.refresh_credential("claude.json").await }
    });
    f.granted().await;
    let (entered, release) = stall_next_write(&f.dir.join("claude.json"));
    f.mock.gate.add_permits(1);
    tokio::task::spawn_blocking(move || entered.recv_timeout(WAIT))
        .await
        .unwrap()
        .expect("the commit reaches its write");
    refresh.abort();
    assert!(refresh.await.unwrap_err().is_cancelled());
    let lock = f.rt.store.prepare_lock("claude.json");
    let early = tokio::time::timeout(Duration::from_millis(300), lock.clone().lock_owned()).await;
    assert!(early.is_err(), "the detached commit still holds the lock");
    release.send(()).unwrap();
    let _held = tokio::time::timeout(WAIT, lock.lock_owned()).await.unwrap();
    assert_eq!(f.tokens("claude.json", &["/refresh_token"]), ["claude-ref-refreshed"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_waits_for_the_file_lock_and_adopts_what_another_process_rotated() {
    let (days, minutes) = (TimeDelta::days(5), TimeDelta::minutes(2));
    let f = Disk::new(&[(
        "codex.json",
        &codex_file(("keep", days), ("old", "oaiapp_shared", minutes)),
    )])
    .await;
    let path = f.dir.join("codex.json");
    let lock = lock_file(&path).unwrap();
    let refresh = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, "codex.json").await }
    });
    lock_waited(&path).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!refresh.is_finished(), "the refresh waits for the lock");
    assert_eq!(f.grants(), [], "nothing refreshes under another process's lock");
    f.save(
        "codex.json",
        &codex_file(("keep", days), ("other", "oaiapp_shared", TimeDelta::hours(1))),
    );
    drop(lock);
    joined(refresh).await.unwrap();
    assert_eq!(f.grants(), [], "the rotated token is not refreshed again");
    assert_eq!(
        f.tokens(
            "codex.json",
            &["/access_token", "/siwc/access_token", "/siwc/refresh_token"]
        ),
        ["outer-keep", "siwc-other", "siwc-ref-other"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_spends_the_tokens_on_disk_not_the_stale_snapshot() {
    let (hour, minute) = (TimeDelta::hours(1), TimeDelta::minutes(1));
    let f = Disk::new(&[("codex.json", &codex_file(("A", hour), ("A", "oaiapp_A", minute)))]).await;
    f.save("codex.json", &codex_file(("B", hour), ("B", "oaiapp_B", minute)));
    prepare(&f.rt, "codex.json").await.unwrap();
    assert_eq!(
        f.grants(),
        [
            ("outer", "outer-ref-B".to_owned(), CLIENT_ID.to_owned()),
            ("siwc", "siwc-ref-B".to_owned(), "oaiapp_B".to_owned()),
        ]
    );
    let fields = [
        "/access_token",
        "/refresh_token",
        "/siwc/access_token",
        "/siwc/client_id",
    ];
    assert_eq!(
        f.tokens("codex.json", &fields),
        [
            "outer-access-refreshed",
            "outer-ref-refreshed",
            "siwc-access-refreshed",
            "oaiapp_B"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_keeps_its_result_when_the_watcher_loads_the_adopted_tokens() {
    let (days, minute) = (TimeDelta::days(5), TimeDelta::minutes(1));
    let file_a = codex_file(("keep", days), ("A", "oaiapp_A", minute));
    let f = Disk::gated(&[("codex.json", &file_a)], 0).await;
    let disk_b = codex_file(("keep", days), ("B", "oaiapp_B", minute));
    f.save("codex.json", &disk_b);
    let refresh = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, "codex.json").await }
    });
    f.granted().await;
    edit(&f, "codex.json", json!({"siwc": disk_b["siwc"]}));
    f.mock.gate.add_permits(1);
    joined(refresh).await.unwrap();
    assert_eq!(f.grants(), [("siwc", "siwc-ref-B".to_owned(), "oaiapp_B".to_owned())]);
    assert_eq!(
        f.tokens("codex.json", &["/siwc/access_token", "/siwc/refresh_token"]),
        ["siwc-access-refreshed", "siwc-ref-refreshed"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_adopts_a_rotated_file_whatever_its_type_spelling() {
    let (days, hour) = (TimeDelta::days(5), TimeDelta::hours(1));
    let mut file = codex_file(("A", days), ("keep", "oaiapp_x", hour));
    file["type"] = "Codex".into();
    file["use_siwc"] = false.into();
    let f = Disk::new(&[("codex.json", &file)]).await;
    let mut rotated = file.clone();
    rotated["access_token"] = "outer-B".into();
    rotated["refresh_token"] = "outer-ref-B".into();
    f.save("codex.json", &rotated);
    assert!(after_401(&f.rt, &f.current("codex.json")).await.is_some());
    assert_eq!(f.grants(), []);
    assert_eq!(
        f.tokens("codex.json", &["/type", "/access_token", "/refresh_token"]),
        ["Codex", "outer-B", "outer-ref-B"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_codex_token_adopts_a_rotated_file_and_a_corrupt_file_refreshes_nothing() {
    let (days, hour) = (TimeDelta::days(5), TimeDelta::hours(1));
    let f = Disk::new(&[(
        "codex.json",
        &codex_file(("keep", days), ("rejected", "oaiapp_x", hour)),
    )])
    .await;
    f.save("codex.json", &codex_file(("keep", days), ("other", "oaiapp_x", hour)));
    let refreshed = after_401(&f.rt, &f.current("codex.json")).await.expect("adopted");
    assert_eq!(f.grants(), []);
    assert_eq!(refreshed.metadata["siwc"]["access_token"], "siwc-other");
    assert_eq!(
        f.tokens("codex.json", &["/siwc/access_token", "/siwc/refresh_token"]),
        ["siwc-other", "siwc-ref-other"]
    );
    f.backend.save(&f.dir.join("codex.json"), b"{corrupt").unwrap();
    assert!(after_401(&f.rt, &refreshed).await.is_none());
    assert_eq!(f.grants(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_codex_token_refreshes_when_the_file_rotated_only_its_refresh_token() {
    let (days, hour) = (TimeDelta::days(5), TimeDelta::hours(1));
    for (use_siwc, prefix, client, root) in [(true, "siwc", "oaiapp_x", "/siwc"), (false, "outer", CLIENT_ID, "")] {
        let mut file = codex_file(("A", days), ("A", "oaiapp_x", hour));
        file["use_siwc"] = use_siwc.into();
        let f = Disk::new(&[("codex.json", &file)]).await;
        *file.pointer_mut(&format!("{root}/refresh_token")).unwrap() = format!("{prefix}-ref-B").into();
        f.save("codex.json", &file);
        let refreshed = after_401(&f.rt, &f.current("codex.json")).await;
        assert_eq!(f.grants(), [(prefix, format!("{prefix}-ref-B"), client.to_owned())]);
        assert!(refreshed.is_some(), "use_siwc {use_siwc}");
        assert_eq!(
            f.tokens("codex.json", &[&format!("{root}/access_token")]),
            [format!("{prefix}-access-refreshed")]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_of_an_adopted_partition_lands_after_an_edit_to_the_snapshot() {
    let (days, minute) = (TimeDelta::days(5), TimeDelta::minutes(1));
    let f = Disk::new(&[("codex.json", &codex_file(("keep", days), ("A", "oaiapp_x", minute)))]).await;
    let path = f.dir.join("codex.json");
    let lock = lock_file(&path).unwrap();
    let refresh = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, "codex.json").await }
    });
    lock_waited(&path).await;
    edit(&f, "codex.json", json!({"priority": 7}));
    let mut rotated = codex_file(("keep", days), ("B", "oaiapp_x", minute));
    rotated["priority"] = 7.into();
    f.save("codex.json", &rotated);
    drop(lock);
    joined(refresh).await.unwrap();
    assert_eq!(f.grants(), [("siwc", "siwc-ref-B".to_owned(), "oaiapp_x".to_owned())]);
    assert_eq!(
        f.tokens(
            "codex.json",
            &["/siwc/access_token", "/siwc/refresh_token", "/priority"]
        ),
        [json!("siwc-access-refreshed"), json!("siwc-ref-refreshed"), json!(7)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_codex_refresh_writes_its_tokens_before_another_process_reads_the_file() {
    let (days, minute) = (TimeDelta::days(5), TimeDelta::minutes(1));
    let file = codex_file(("keep", days), ("A", "oaiapp_x", minute));
    let f = Disk::gated(&[("codex.json", &file)], 0).await;
    let other = f.other_process();
    let refresh = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, "codex.json").await }
    });
    f.granted().await;
    refresh.abort();
    assert!(refresh.await.unwrap_err().is_cancelled());
    let waiting = tokio::spawn(async move { prepare(&other, "codex.json").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "the other process waits for the lock");
    f.mock.gate.add_permits(10);
    let adopted = joined(waiting).await.unwrap();
    assert_eq!(f.grants(), [("siwc", "siwc-ref-A".to_owned(), "oaiapp_x".to_owned())]);
    assert_eq!(adopted.metadata["siwc"]["refresh_token"], "siwc-ref-refreshed");
    let written: Value = serde_json::from_slice(&std::fs::read(f.dir.join("codex.json")).unwrap()).unwrap();
    assert_eq!(written["siwc"]["refresh_token"], "siwc-ref-refreshed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_lands_over_the_snapshot_tokens_restored_while_it_ran() {
    let (days, minute) = (TimeDelta::days(5), TimeDelta::minutes(1));
    let file_a = codex_file(("A", minute), ("A", "oaiapp_x", days));
    let f = Disk::gated(&[("codex.json", &file_a)], 0).await;
    let mut file_b = codex_file(("A", minute), ("B", "oaiapp_x", days));
    file_b["siwc"]["expired"] = serde_json::from_str("9007199254740993").unwrap();
    file_b["siwc"]["last_refresh"] = serde_json::from_str("2000000000.0").unwrap();
    f.save("codex.json", &file_b);
    let refresh = tokio::spawn({
        let rt = f.rt.clone();
        async move { prepare(&rt, "codex.json").await }
    });
    f.granted().await;
    let mut restored = file_a.clone();
    restored["openapi-location"] = "x".into();
    restored["opaque"] = u64::MAX.into();
    f.save("codex.json", &restored);
    f.mock.gate.add_permits(1);
    joined(refresh).await.unwrap();
    assert_eq!(f.grants(), [("outer", "outer-ref-A".to_owned(), CLIENT_ID.to_owned())]);
    let fields = ["/access_token", "/siwc/access_token", "/siwc/refresh_token"];
    assert_eq!(
        f.tokens("codex.json", &fields),
        ["outer-access-refreshed", "siwc-B", "siwc-ref-B"]
    );
    let written = std::fs::read_to_string(f.dir.join("codex.json")).unwrap();
    for want in [
        r#""expired":9007199254740993,"#,
        r#""opaque":18446744073709551615,"#,
        r#""last_refresh":2000000000,"#,
        r#""openapi_location":"x""#,
    ] {
        assert!(written.contains(want), "{want} in {written}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_refresh_restores_a_damaged_working_copy_after_its_grant() {
    let (days, minute) = (TimeDelta::days(5), TimeDelta::minutes(1));
    let file = codex_file(("keep", days), ("A", "oaiapp_x", minute));
    for truncate in [false, true] {
        let f = Disk::gated(&[("codex.json", &file)], 0).await;
        let path = f.dir.join("codex.json");
        let refresh = tokio::spawn({
            let rt = f.rt.clone();
            async move { prepare(&rt, "codex.json").await }
        });
        f.granted().await;
        match truncate {
            true => std::fs::write(&path, r#"{"type":"#).unwrap(),
            false => std::fs::remove_file(&path).unwrap(),
        }
        f.mock.gate.add_permits(1);
        let answered = joined(refresh).await.expect("the refresh succeeds");
        assert_eq!(answered.metadata["siwc"]["refresh_token"], "siwc-ref-refreshed");
        let disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk, Value::Object(f.current("codex.json").metadata.clone()));
        assert!(!f.current("codex.json").disabled);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_jobs_cancelled_management_refresh_saves_rotated_tokens() {
    for (name, file, old, new) in [
        (
            "codex.json",
            json!({"type":"codex","access_token":"old","refresh_token":"outer-ref-A"}),
            "outer-ref-A",
            "outer-ref-refreshed",
        ),
        (
            "kimi.json",
            json!({"type":"kimi","access_token":"old","refresh_token":"kimi-ref-A"}),
            "kimi-ref-A",
            "kimi-ref-refreshed",
        ),
        (
            "claude.json",
            claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(1)),
            "claude-ref-A",
            "claude-ref-refreshed",
        ),
        (
            "xai.json",
            json!({"type":"xai","access_token":"old","refresh_token":"xai-ref-A"}),
            "xai-ref-A",
            "outer-ref-refreshed",
        ),
    ] {
        let f = Disk::gated(&[(name, &file)], 0).await;
        if name == "xai.json" {
            edit(
                &f,
                name,
                json!({"token_endpoint": format!("{}/oauth/token", f.mock.base)}),
            );
        }
        let refresh = tokio::spawn({
            let rt = f.rt.clone();
            async move { rt.refresh_credential(name).await }
        });
        f.granted().await;
        refresh.abort();
        assert!(refresh.await.unwrap_err().is_cancelled());
        assert_eq!(f.tokens(name, &["/refresh_token"]), [old]);
        f.mock.gate.add_permits(1);
        let lock = f.rt.store.prepare_lock(name);
        let _held = tokio::time::timeout(WAIT, lock.lock_owned()).await.unwrap();
        assert_eq!(f.tokens(name, &["/refresh_token"]), [new], "{name}");
    }
}
