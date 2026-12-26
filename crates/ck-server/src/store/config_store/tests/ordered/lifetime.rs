//! Management pins and shutdown around the owner.

use super::patches::seed_protocol_credential;
use super::*;

#[test]
fn last_management_pin_outlives_admission_and_joins_same_owner_cooldown() {
    struct Observed {
        db: Arc<CredentialDb>,
        entered: mpsc::Sender<()>,
        joined: mpsc::Sender<()>,
    }
    impl Backend for Observed {
        fn load(&self) -> Result<Vec<ck_utils::cooldown::Record>, String> {
            self.db.load()
        }
        fn save(&self, records: Vec<ck_utils::cooldown::Record>, now: std::time::SystemTime) -> Result<(), String> {
            let _ = self.entered.send(());
            Backend::save(&*self.db, records, now)
        }
    }
    impl Drop for Observed {
        fn drop(&mut self) {
            self.joined.send(()).unwrap();
        }
    }
    for failure in 0..3 {
        let f = Fixture::new();
        let required = f
            .store
            .install_configuration(move |view| {
                if failure == 1 && view.change == ConfigurationChange::Committed {
                    anyhow::bail!("private later adapter error");
                }
                Ok(())
            })
            .unwrap();
        let (entered, waiting) = mpsc::channel();
        let (joined, stopped) = mpsc::channel();
        f.rt.store().set_cooldown_backend(Arc::new(Observed {
            db: f.db.clone(),
            entered,
            joined,
        }));
        let (at_hook, hook_entered) = mpsc::channel();
        let (dropped, drop_done) = mpsc::channel();
        let _hold = installation_effects::once(&f.db.auth_dir(), Stage::RuntimeDerivedTail, move || {
            // The combined publication now starts the writer after reconciliation.
            receive(&waiting); // The save needs this command's database owner.
            at_hook.send(()).unwrap();
            receive(&drop_done);
            assert_ne!(failure, 2, "private last-owner installation panic");
            Ok(())
        });
        let Fixture {
            dir,
            store,
            db,
            rt,
            management,
        } = f;
        let weak = Arc::downgrade(&rt);
        let release = std::thread::spawn(move || {
            receive(&hook_entered);
            drop((management, rt));
            dropped.send(()).unwrap();
        });
        let result = store.import_yaml(
            "routing: {strategy: fill-first, cooldown: {save-cooldown-status: true}}\n",
            "test",
            "",
        );
        assert_eq!(result.is_err(), failure != 0);
        release.join().unwrap();
        receive(&stopped); // Last backend reference is released only after Writer joins.
        assert!(weak.upgrade().is_none());
        drop((required, db, store));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn dispatch_pins_unlock_before_error_panic_and_failed_registration_cleanup() {
    struct Pin {
        store: std::sync::Weak<ConfigStore>,
        released: mpsc::Sender<()>,
    }
    impl Drop for Pin {
        fn drop(&mut self) {
            let store = self.store.upgrade().unwrap();
            assert!(
                store.writer.try_lock().is_ok(),
                "component destructor ran inside admission"
            );
            self.released.send(()).unwrap();
        }
    }
    for initial in [false, true] {
        for panic in [false, true] {
            let f = Fixture::new();
            let (released, done) = mpsc::channel();
            let pin = Mutex::new(Some(Arc::new(Pin {
                store: Arc::downgrade(&f.store),
                released,
            })));
            let weak = Arc::downgrade(&f.store);
            let registration = f.store.install_configuration(move |view| {
                if initial || view.change == ConfigurationChange::Committed {
                    if let Some(pin) = pin.lock().unwrap().take() {
                        weak.upgrade().unwrap().pin_configuration_owner(pin);
                    }
                    assert!(!panic, "private pin failure");
                    anyhow::bail!("private pin error");
                }
                Ok(())
            });
            if initial {
                assert!(registration.is_err());
            } else {
                let registration = registration.unwrap();
                assert!(
                    f.store
                        .import_yaml("routing: {strategy: fill-first}\n", "test", "")
                        .is_err()
                );
                drop(registration);
            }
            receive(&done);
            f.store
                .import_yaml("routing: {strategy: round-robin}\n", "test", "")
                .unwrap();
            f.finish();
        }
    }
}

#[test]
fn explicit_shutdown_drains_normalization_queued_behind_the_owner_before_cleanup() {
    use std::future::Future;
    use std::task::Poll;
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let f = Fixture::new();
        let credential = seed_protocol_credential(&f);
        let source = match &credential.source {
            ck_provider::credential::Source::File(p) => p.clone(),
            _ => unreachable!(),
        };
        let (committed, observed) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let held = Mutex::new(held);
        let subscription = f
            .store
            .subscribe_configuration(move |view| {
                if view.change == ConfigurationChange::Committed {
                    committed.send(()).unwrap();
                    receive(&held.lock().unwrap());
                }
                Ok(())
            })
            .unwrap();
        let writer = {
            let store = f.store.clone();
            std::thread::spawn(move || {
                store
                    .import_yaml("routing: {strategy: fill-first}\n", "test", "")
                    .unwrap()
            })
        };
        receive(&observed);
        drop(crate::testing::select(&f.rt.control, f.rt.store(), "codex", "probe", &[]).unwrap());
        let mut shutdown = Box::pin(f.rt.clone().finish_shutdown());
        std::future::poll_fn(|cx| {
            assert!(
                matches!(shutdown.as_mut().poll(cx), Poll::Pending),
                "shutdown passed a queued normalizer"
            );
            Poll::Ready(())
        })
        .await;
        release.send(()).unwrap();
        writer.join().unwrap();
        shutdown.await.unwrap();
        let normalized: Json = serde_json::from_slice(&std::fs::read(&source).unwrap()).unwrap();
        assert_eq!(normalized["disabled"], false);
        let weak = Arc::downgrade(f.rt.store());
        let dir = f.dir.clone();
        drop(subscription);
        f.finish();
        assert!(weak.upgrade().is_none(), "normalizer retained the deleted fixture");
        assert!(!dir.exists());
    });
    executor.shutdown_timeout(Duration::from_secs(10));
}
