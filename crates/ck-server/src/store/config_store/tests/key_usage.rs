//! The saved counts follow the client key resources they belong to.

use std::sync::Arc;
use std::time::Duration;

use ck_quota::{Image, Limit, Quota, Record, Reset, Store as _, TokioClock, Usage};

use super::*;

fn counted(id: &str, used: u64, reset: Reset) -> (String, Record) {
    let since = chrono::NaiveDate::from_ymd_opt(2026, 3, 1).filter(|_| reset != Reset::Never);
    (
        id.to_owned(),
        Record {
            generation: 1,
            unit: ck_quota::Unit::Tokens,
            used,
            reset,
            since,
        },
    )
}

fn limited(key: &str, tokens: u64, reset: &str) -> Json {
    json!({"key": key, "limit": {"tokens": tokens, "reset": reset}})
}

fn write(store: &ConfigStore, spec: Json) {
    store.commit(&[put("client-key", "a", spec)], "t", "", false).unwrap();
}

/// A store whose key `a` has used 7 of 10 tokens this month.
fn store() -> (ConfigStore, Image) {
    let store = ConfigStore::memory();
    write(&store, limited("ck-a", 10, "month"));
    let image = Image::from([counted("a", 7, Reset::Month)]);
    store.save(&image).unwrap();
    (store, image)
}

#[test]
fn a_new_value_amount_or_switch_keeps_the_count() {
    let (store, image) = store();
    let mut switched = limited("ck-b", 3, "month");
    switched["disabled"] = json!(true);
    switched["expires-at"] = json!("2020-01-01T00:00:00Z");
    for spec in [limited("ck-b", 10, "month"), limited("ck-b", 3, "month"), switched] {
        write(&store, spec);
        assert_eq!(ck_quota::Store::load(&store).unwrap(), image);
    }
}

#[test]
fn another_period_no_limit_or_a_deletion_drops_the_count() {
    let delete = Op::Delete {
        kind: "client-key".into(),
        id: "a".into(),
        if_rev: None,
    };
    for op in [
        put("client-key", "a", limited("ck-a", 10, "week")),
        put(
            "client-key",
            "a",
            json!({"key":"ck-a","limit":{"usd":10,"reset":"month"}}),
        ),
        put("client-key", "a", json!({"key": "ck-a"})),
        delete,
    ] {
        let (store, image) = store();
        store.commit(&[op], "t", "", false).unwrap();
        assert!(ck_quota::Store::load(&store).unwrap().is_empty());
        // A save that was under way with the older counts brings nothing back.
        store.save(&image).unwrap();
        assert!(ck_quota::Store::load(&store).unwrap().is_empty());
        write(&store, limited("ck-a", 10, "month"));
        assert!(ck_quota::Store::load(&store).unwrap().is_empty());
    }
}

#[test]
fn the_counts_outlive_the_process_and_make_no_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let image = Image::from([counted("a", 7, Reset::Day)]);
    let store = crate::testing::config_store(&path).unwrap();
    write(&store, limited("ck-a", 10, "day"));
    let revision = store.snapshot().0;
    ck_quota::Store::save(&store, &image).unwrap();
    assert_eq!(store.snapshot().0, revision, "a count is no configuration");
    drop(store);
    let store = ConfigStore::open_existing(&path).unwrap();
    assert_eq!(ck_quota::Store::load(&store).unwrap(), image);
}

#[test]
fn usd_count_survives_a_new_amount_and_restart_but_not_a_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let store = crate::testing::config_store(&path).unwrap();
    write(&store, json!({"key":"ck-a","limit":{"usd":1,"reset":"day"}}));
    let mut image = Image::from([counted("a", 1_000_000_001, Reset::Day)]);
    image.get_mut("a").unwrap().unit = ck_quota::Unit::NanoUsd;
    store.save(&image).unwrap();
    write(&store, json!({"key":"ck-b","limit":{"usd":2,"reset":"day"}}));
    drop(store);
    let store = ConfigStore::open_existing(&path).unwrap();
    assert_eq!(ck_quota::Store::load(&store).unwrap(), image);
    write(&store, limited("ck-b", 2, "day"));
    store.save(&image).unwrap();
    assert!(ck_quota::Store::load(&store).unwrap().is_empty());
}

/// Admits the key `a` and charges it `tokens`.
fn charge(quota: &Quota, tokens: u64) {
    let mut scope = quota.admit("a").unwrap().expect("a limited key").scope();
    scope.observe(Usage {
        total: Some(tokens),
        ..Usage::default()
    });
    quota.settle(scope);
}

/// What a save of 424242 used tokens logs while `store` cannot write.
fn failed_save_log(store: &ConfigStore) -> String {
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
        .finish();
    let image = Image::from([counted("a", 424_242, Reset::Never)]);
    tracing::subscriber::with_default(subscriber, || {
        // The background save may have reached the callsite first, without a subscriber.
        tracing::callsite::rebuild_interest_cache();
        store.save(&image).unwrap_err()
    });
    std::fs::read_to_string(log).unwrap()
}

async fn until(condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition not met");
}

#[tokio::test]
async fn a_failed_save_is_made_good_and_a_stop_keeps_every_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    write(&store, limited("ck-a", 10, "never"));
    let (quota, writer) = ck_quota::start(store.clone(), Arc::new(TokioClock)).await.unwrap();
    let limit = Limit {
        unit: ck_quota::Unit::Tokens,
        amount: 10,
        reset: Reset::Never,
    };
    quota.configure([("a".to_owned(), limit)]);
    let blocked = crate::testing::block_publication(&path);
    charge(&quota, 3);
    until(|| quota.fault().is_some()).await;
    let log = failed_save_log(&store);
    let fault = quota.fault().unwrap();
    assert!(
        log.contains("client key usage was not saved") && log.contains(&fault),
        "{log}"
    );
    assert!(!log.contains("ck-a") && !log.contains("424242"), "{log}");
    drop(blocked);
    until(|| quota.fault().is_none()).await;
    assert_eq!(
        ck_quota::Store::load(&*store).unwrap(),
        Image::from([counted("a", 3, Reset::Never)])
    );
    // Gathered behind the save above, so only the stop writes it this soon.
    charge(&quota, 4);
    writer.shutdown().await.unwrap();
    drop(store);
    let store = ConfigStore::open_existing(&path).unwrap();
    assert_eq!(
        ck_quota::Store::load(&store).unwrap(),
        Image::from([counted("a", 7, Reset::Never)])
    );
}

#[test]
fn unreadable_count_warns_once_and_keeps_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let store = crate::testing::config_store(&path).unwrap();
    write(&store, limited("ck-a", 10, "month"));
    store
        .commit(
            &[put("client-key", "broken", limited("ck-b", 10, "month"))],
            "t",
            "",
            false,
        )
        .unwrap();
    let image = Image::from([counted("a", 7, Reset::Month)]);
    store.save(&image).unwrap();
    {
        let mut pending = store.writer().unwrap();
        let mut state = store.current().as_ref().clone();
        state.key_usage.insert(
            "broken".into(),
            r#"{"used":7,"reset":"month","since":"2026-12-01"}"#.into(),
        );
        store.accept(state, &mut pending).unwrap();
    }
    drop(store);
    let store = ConfigStore::open_existing(&path).unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        assert_eq!(ck_quota::Store::load(&store).unwrap(), image);
    });
    let text = std::fs::read_to_string(log).unwrap();
    assert_eq!(
        text.lines()
            .filter(|l| l.contains("WARN") && l.contains("broken"))
            .count(),
        1
    );
}

#[test]
fn delayed_save_cannot_undo_reset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let store = crate::testing::config_store(&path).unwrap();
    write(&store, limited("ck-a", 10, "never"));
    let delayed = Image::from([counted("a", 10, Reset::Never)]);
    write(&store, limited("ck-a", 10, "day"));
    write(&store, limited("ck-a", 10, "never"));
    store.save(&delayed).unwrap();
    drop(store);
    let store = ConfigStore::open_existing(&path).unwrap();
    assert!(ck_quota::Store::load(&store).unwrap().is_empty());
}

#[tokio::test]
async fn new_count_after_reset_survives_a_delayed_save() {
    let store = Arc::new(ConfigStore::memory());
    write(&store, limited("ck-a", 10, "never"));
    let (quota, writer) = ck_quota::start(store.clone(), Arc::new(TokioClock)).await.unwrap();
    let configure = |reset| {
        let limit = Limit {
            unit: ck_quota::Unit::Tokens,
            amount: 10,
            reset,
        };
        quota.configure([("a".to_owned(), limit)]);
    };
    configure(Reset::Never);
    charge(&quota, 10);
    until(|| quota.revisions().saved > 0).await;
    let delayed = ck_quota::Store::load(&*store).unwrap();
    write(&store, limited("ck-a", 10, "day"));
    configure(Reset::Day);
    write(&store, limited("ck-a", 10, "never"));
    configure(Reset::Never);
    charge(&quota, 2);
    writer.shutdown().await.unwrap();
    store.save(&delayed).unwrap();
    assert_eq!(ck_quota::Store::load(&*store).unwrap()["a"].used, 2);
}
