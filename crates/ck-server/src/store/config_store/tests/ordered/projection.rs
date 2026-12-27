//! Failed, interrupted and unsubscribing projections.

use super::*;

/// A failed installation unregisters its projection and binds no runtime.
fn assert_failed_installations_leave_nothing(f: &Fixture, panic: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let leaked = Arc::new(AtomicUsize::new(0));
    let count = leaked.clone();
    assert!(
        f.store
            .install_configuration(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                assert!(!panic, "initial installation panic");
                anyhow::bail!("initial installation failure")
            })
            .is_err()
    );
    f.store
        .import_yaml("routing: {strategy: round-robin}\n", "test", "")
        .unwrap();
    assert_eq!(leaked.load(Ordering::SeqCst), 1, "failed registration must unregister");
    let standalone = crate::testing::runtime_with_db(Config::parse("").unwrap(), vec![], f.db.clone());
    let runtime = standalone.clone();
    assert!(
        f.store
            .install_configuration(move |_| {
                runtime.bind_configuration(|| panic!("private initial binding failure"));
                Ok(())
            })
            .is_err()
    );
    assert!(
        standalone.publish_config(Config::parse("").unwrap()),
        "failed registration must not leave an initially unbound runtime half-bound"
    );
    drop(standalone);
}

#[test]
fn required_projection_failure_retains_recovery_and_withholds_ordinary_success() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    for panic in [false, true] {
        let f = Fixture::new();
        let fail = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let failed = fail.clone();
        let counted = attempts.clone();
        let required = f
            .store
            .install_configuration(move |view| {
                if view.change == ConfigurationChange::Committed {
                    counted.fetch_add(1, Ordering::SeqCst);
                    if failed.load(Ordering::SeqCst) {
                        assert!(!panic, "private required projection panic");
                        anyhow::bail!("private required projection failure");
                    }
                }
                Ok(())
            })
            .unwrap();
        let broken = f
            .store
            .subscribe_configuration(|_| anyhow::bail!("ordinary failure"))
            .unwrap();
        let panicking = f.store.subscribe_configuration(|_| panic!("ordinary panic")).unwrap();
        let (tx, rx) = mpsc::channel();
        let subscriber = f
            .store
            .subscribe_configuration(move |v| {
                tx.send(v.revision).unwrap();
                Ok(())
            })
            .unwrap();
        let initial = receive(&rx);
        let mut runtime_changes = f.rt.subscribe_config();
        assert!(
            f.store
                .import_yaml("routing: {strategy: fill-first}\n", "test", "")
                .is_err(),
            "a durable configuration with incomplete required projection must not be acknowledged"
        );
        assert!(rx.try_recv().is_err());
        assert!(
            runtime_changes.try_next().is_none(),
            "runtime success notification must also wait"
        );
        assert!(f.db.save(&f.db.auth_dir().join("blocked.json"), b"{}").is_err());
        assert!(f.db.read(&f.db.auth_dir().join("blocked.json")).unwrap().is_none());
        let cold_path = f.dir.join("required-failure-cold-copy.db");
        std::fs::copy(f.store.path().unwrap(), &cold_path).unwrap();
        let cold = crate::testing::config_store(&cold_path).unwrap();
        assert_eq!(cold.load().unwrap().config.routing.strategy, Strategy::FillFirst);
        drop(cold);
        fail.store(false, Ordering::SeqCst);
        let retried = f
            .store
            .import_yaml("routing: {strategy: fill-first}\n", "test", "")
            .unwrap();
        assert!(!retried.written);
        assert_eq!(receive(&rx), initial + 1);
        assert!(runtime_changes.try_next().is_some());
        assert!(rx.try_recv().is_err());
        assert!(attempts.load(Ordering::SeqCst) >= 3);
        assert_failed_installations_leave_nothing(&f, panic);
        drop((required, broken, panicking, subscriber));
        f.finish();
    }
}

#[test]
fn destroying_callback_captures_unsubscribes_without_the_list_lock() {
    let f = Fixture::new();
    let a = f.store.subscribe_configuration(|_| Ok(())).unwrap();
    let b = f
        .store
        .subscribe_configuration(move |_| {
            let _ = &a;
            Ok(())
        })
        .unwrap();
    drop(b);
    let (tx, rx) = mpsc::channel();
    let c = f
        .store
        .subscribe_configuration(move |v| {
            tx.send(v.revision).unwrap();
            Ok(())
        })
        .unwrap();
    let initial = receive(&rx);
    let committed = f
        .store
        .import_yaml("routing: {strategy: fill-first}\n", "test", "")
        .unwrap();
    assert_eq!(receive(&rx), committed.rev);
    assert!(committed.rev > initial);
    drop(c);
    f.finish();
}

#[test]
fn management_retries_an_interrupted_projection_before_success_notifications() {
    for tail in [false, true] {
        let f = Fixture::new();
        let (tx, rx) = mpsc::channel();
        let subscriber = f
            .store
            .subscribe_configuration(move |v| {
                tx.send(v.revision).unwrap();
                Ok(())
            })
            .unwrap();
        let initial = receive(&rx);
        let mut changes = f.rt.subscribe_config();
        let _tail = if tail {
            Some(installation_effects::once(
                &f.db.auth_dir(),
                Stage::RuntimeDerivedTail,
                || panic!("interrupted runtime derived tail"),
            ))
        } else {
            crate::management::api::BEFORE_RECONCILE.lock().unwrap().push((
                f.db.auth_dir(),
                Box::new(|| panic!("interrupted credential projection")),
            ));
            None
        };
        let yaml = "routing: {strategy: fill-first}\napi-keys: {claude: [{keys: [{api-key: private-fixture-key}]}]}\n";
        assert!(f.store.import_yaml(yaml, "test", "").is_err());
        let interrupted = f.rt.routing_snapshot();
        let expected = if tail {
            Strategy::FillFirst
        } else {
            Strategy::RoundRobin
        };
        assert_eq!(interrupted.view.config().routing.strategy, expected);
        assert_eq!(!interrupted.credentials.is_empty(), tail);
        assert!(changes.try_next().is_none());
        assert!(rx.try_recv().is_err());
        f.db.save(&f.db.auth_dir().join("recovery.json"), b"{}").unwrap();
        let retried = f.store.load().unwrap();
        assert_eq!(f.management.published_rev(), retried.rev);
        assert_eq!(
            f.store.load().unwrap().config.routing.strategy,
            f.rt.request_snapshot().0.config().routing.strategy
        );
        assert!(!f.rt.store().snapshot().is_empty(), "credential projection must finish");
        assert!(changes.try_next().is_some());
        assert_eq!(receive(&rx), initial + 1);
        f.db.save(&f.db.auth_dir().join("recovery.json"), b"{}").unwrap();
        assert!(changes.try_next().is_none());
        assert!(rx.try_recv().is_err());
        drop(subscriber);
        f.finish();
    }
}
