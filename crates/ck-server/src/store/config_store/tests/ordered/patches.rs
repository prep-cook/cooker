//! Public credential patches beside configuration commands.

use super::*;

pub(super) fn seed_protocol_credential(f: &Fixture) -> Arc<ck_provider::credential::Credential> {
    let path = f.db.auth_dir().join("protocol.json");
    f.db.save(&path, br#"{"type":"codex","access_token":"T0","refresh_token":"R0"}"#)
        .unwrap();
    let scan = f.db.scan(&f.rt.config()).unwrap();
    f.rt.store().reconcile_scanned(scan.credentials, &scan.read);
    f.rt.store()
        .snapshot()
        .into_iter()
        .find(|c| c.str("access_token") == Some("T0"))
        .unwrap()
}

fn protocol_patch(f: &Fixture, credential: &ck_provider::credential::Credential) {
    let mut patch = ck_provider::credential::MetadataPatch::default();
    patch.set.insert("access_token".into(), json!("T1"));
    f.rt.store()
        .apply_patch(&credential.id, credential.revision, &patch)
        .unwrap();
}

#[test]
fn configuration_and_public_credential_patch_complete_coherently() {
    let f = Fixture::new();
    let credential = seed_protocol_credential(&f);
    let (events, received) = mpsc::channel();
    let rt = Arc::downgrade(&f.rt);
    let subscription = f
        .store
        .subscribe_configuration(move |view| {
            let rt = rt.upgrade().unwrap();
            let (snapshot, _) = rt.request_snapshot();
            assert_eq!(view.config.routing.strategy, snapshot.config().routing.strategy);
            events.send(view.revision).unwrap();
            Ok(())
        })
        .unwrap();
    receive(&received);
    let (entered, entry) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let fault = installation::once(f.store.path().unwrap(), installation::Stage::BeforeReplace, move || {
        entered.send(()).unwrap();
        receive(&proceed);
        Ok(())
    });
    let store = f.store.clone();
    let config = std::thread::spawn(move || store.import_yaml("routing: {strategy: fill-first}\n", "test", ""));
    receive(&entry);
    let (started, starting) = mpsc::channel();
    let (done, completed) = mpsc::channel();
    let rt = f.rt.clone();
    let patch = std::thread::spawn(move || {
        started.send(()).unwrap();
        let mut patch = ck_provider::credential::MetadataPatch::default();
        patch.set.insert("access_token".into(), json!("T1"));
        let result = rt.store().apply_patch(&credential.id, credential.revision, &patch);
        done.send(()).unwrap();
        result
    });
    receive(&starting);
    release.send(()).unwrap();
    receive(&completed);
    let committed = config.join().unwrap().unwrap();
    patch.join().unwrap().unwrap();
    assert_eq!(receive(&received), committed.rev);
    assert!(received.try_recv().is_err());
    assert_eq!(f.rt.config().routing.strategy, Strategy::FillFirst);
    let scan = f.db.scan(&f.rt.config()).unwrap();
    assert_eq!(scan.credentials[0].str("access_token"), Some("T1"));
    assert_eq!(f.rt.store().snapshot()[0].str("access_token"), Some("T1"));
    drop((fault, subscription));
    f.finish();
}

#[test]
fn pending_configuration_recovers_inside_public_credential_patch() {
    let f = Fixture::new();
    let credential = seed_protocol_credential(&f);
    let (tx, rx) = mpsc::channel();
    let subscription = f
        .store
        .subscribe_configuration(move |view| {
            tx.send(view.revision).unwrap();
            Ok(())
        })
        .unwrap();
    let initial = receive(&rx);
    let fault = installation::once(f.store.path().unwrap(), installation::Stage::BeforeReplace, || {
        Err(std::io::Error::other("private publication fault"))
    });
    assert!(
        f.store
            .import_yaml("routing: {strategy: fill-first}\n", "test", "")
            .is_err()
    );
    assert_eq!(f.store.load().unwrap().rev, initial);
    drop(fault);
    protocol_patch(&f, &credential);
    assert_eq!(receive(&rx), initial + 1);
    assert!(
        rx.try_recv().is_err(),
        "credential persistence is not a configuration event"
    );
    assert_eq!(f.rt.config().routing.strategy, Strategy::FillFirst);
    let copy = f.dir.join("protocol-cold-copy.db");
    std::fs::copy(f.store.path().unwrap(), &copy).unwrap();
    let cold = crate::testing::config_store(&copy).unwrap();
    assert_eq!(cold.load().unwrap().config.routing.strategy, Strategy::FillFirst);
    drop(cold);
    assert_eq!(
        f.db.scan(&f.rt.config()).unwrap().credentials[0].str("access_token"),
        Some("T1")
    );
    drop(subscription);
    f.finish();
}

#[test]
fn grant_merge_preserves_the_original_incomplete_configuration_event_once() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = Fixture::new();
    let fail = Arc::new(AtomicBool::new(true));
    let failed = fail.clone();
    let required = f
        .store
        .install_configuration(move |view| {
            if view.change == ConfigurationChange::Committed && failed.load(Ordering::Acquire) {
                anyhow::bail!("incomplete required projection");
            }
            Ok(())
        })
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let subscription = f
        .store
        .subscribe_configuration(move |view| {
            tx.send((view.revision, view.digest.clone(), view.config.routing.strategy))
                .unwrap();
            Ok(())
        })
        .unwrap();
    let initial = receive(&rx);
    let mut changes = f.rt.subscribe_config();
    assert!(
        f.store
            .import_yaml("routing: {strategy: fill-first}\n", "test", "original")
            .is_err()
    );
    let advanced = f.store.load().unwrap();
    assert_eq!(advanced.rev, initial.0 + 1);
    assert!(rx.try_recv().is_err());
    let auth = f.db.auth_dir().join("granted.json");
    assert!(
        f.db.granted_command()
            .unwrap()
            .save(&auth, br#"{"refresh_token":"R1","opaque":[1,2]}"#)
            .is_err()
    );
    assert!(rx.try_recv().is_err());
    assert!(changes.try_next().is_none());
    fail.store(false, Ordering::Release);
    f.db.admit_work().unwrap();
    assert_eq!(receive(&rx), (advanced.rev, advanced.digest, Strategy::FillFirst));
    assert!(rx.try_recv().is_err());
    assert!(changes.try_next().is_some());
    assert_eq!(
        f.db.read(&auth).unwrap().unwrap(),
        br#"{"refresh_token":"R1","opaque":[1,2]}"#
    );
    f.db.save(&auth, br#"{"refresh_token":"R1","opaque":[1,2],"label":"edit"}"#)
        .unwrap();
    assert!(
        rx.try_recv().is_err(),
        "credential-only changes are not configuration events"
    );
    drop((subscription, required));
    f.finish();
}
