//! Behavioral tests at the public command/subscription ports, with real private
//! SQLite artifacts and filesystem-effect faults. No State-layout assertions.
use super::*;
use crate::store::cooldowns::Backend;
use crate::store::credential_store::CredentialDb;
use crate::testing::installation_effects::{self, Stage};
use ck_config::routing::Strategy;
use ck_quota::upstream::Record;
use ck_utils::config_db::installation;
use std::sync::mpsc;
use std::time::Duration;

mod intelligence;
mod lifetime;
mod patches;
mod projection;

fn disk_config(text: &str) -> (PathBuf, Arc<ConfigStore>) {
    let dir = Path::new("/var/tmp").join(format!("management-integ-ordered-{}", uuid::Uuid::new_v4()));
    let store = Arc::new(crate::testing::config_store(&dir.join("config.db")).unwrap());
    store.import_yaml(text, "test", "").unwrap();
    (dir, store)
}
fn runtime(text: &str, config: &Arc<ConfigStore>) -> Arc<crate::Runtime> {
    let db = CredentialDb::initialize(config.clone()).unwrap();
    crate::testing::runtime_with_db(Config::parse(text).unwrap(), vec![], db)
}
fn receive<T>(receiver: &mpsc::Receiver<T>) -> T {
    receiver.recv_timeout(Duration::from_secs(10)).unwrap()
}

struct Fixture {
    dir: PathBuf,
    store: Arc<ConfigStore>,
    db: Arc<CredentialDb>,
    rt: Arc<crate::Runtime>,
    management: Arc<crate::management::api::Management>,
}

impl Fixture {
    fn new() -> Self {
        let dir = Path::new("/var/tmp").join(format!("cooker-ordered-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let store = Arc::new(crate::testing::config_store(&dir.join("config.db")).unwrap());
        store
            .import_yaml("routing: {strategy: round-robin}\n", "test", "")
            .unwrap();
        let db = CredentialDb::initialize(store.clone()).unwrap();
        let rt = crate::testing::runtime_with_db(store.load().unwrap().config, vec![], db.clone());
        let management = crate::management::api::Management::new(rt.clone(), store.clone());
        Self {
            dir,
            store,
            db,
            rt,
            management,
        }
    }

    fn checkpoint(&self) -> PathBuf {
        PathBuf::from(crate::testing::database_connection(&self.store).path().unwrap())
    }

    fn finish(self) {
        let Self {
            dir,
            store,
            db,
            rt,
            management,
        } = self;
        drop((management, rt, db, store));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn service_commit_updates_bound_runtime_before_returning() {
    let f = Fixture::new();
    let mut changes = f.rt.subscribe_config();
    let rt = Arc::downgrade(&f.rt);
    let store = Arc::downgrade(&f.store);
    let (tx, rx) = mpsc::channel();
    let subscription = f
        .store
        .subscribe_configuration(move |view| {
            let rt = rt.upgrade().unwrap();
            let current = store.upgrade().unwrap().load().unwrap();
            assert_eq!(current.rev, view.revision);
            assert_eq!(current.digest, view.digest);
            assert_eq!(rt.config().routing.strategy, view.config.routing.strategy);
            let (snapshot, _) = rt.request_snapshot();
            assert_eq!(view.config.routing.strategy, snapshot.config().routing.strategy);
            tx.send((view.revision, view.config.routing.strategy)).unwrap();
            Ok(())
        })
        .unwrap();
    let initial = receive(&rx);
    // Internal service command: no Management adapter publication afterward.
    let committed = f
        .store
        .import_yaml("routing: {strategy: fill-first}\n", "test", "")
        .unwrap();
    assert_eq!(receive(&rx), (committed.rev, Strategy::FillFirst));
    assert!(committed.rev > initial.0);
    assert_eq!(f.management.published_rev(), committed.rev);
    let delivered = changes.try_next().expect("the commit reaches runtime consumers");
    assert_eq!(delivered.config.routing.strategy, Strategy::FillFirst);
    assert!(changes.try_next().is_none(), "one commit is one runtime delivery");
    drop(subscription);
    f.finish();
}

#[test]
fn runtime_consumers_receive_each_owner_commit_in_order_with_its_view() {
    let f = Fixture::new();
    let mut changes = f.rt.subscribe_config();
    let start = changes.current().sequence;
    // Two commits land before the consumer looks: neither is folded into the other.
    let first = f
        .store
        .import_yaml("routing: {strategy: fill-first}\n", "test", "")
        .unwrap();
    let second = f
        .store
        .import_yaml("routing: {strategy: round-robin}\n", "test", "")
        .unwrap();
    assert!(second.rev > first.rev);
    let a = changes.try_next().expect("the first commit");
    let b = changes.try_next().expect("the second commit");
    assert_eq!(
        (a.sequence, a.config.routing.strategy),
        (start + 1, Strategy::FillFirst)
    );
    assert_eq!(
        (b.sequence, b.config.routing.strategy),
        (start + 2, Strategy::RoundRobin)
    );
    assert!(changes.try_next().is_none());
    // A consumer computing from the view it holds is unaffected by a later commit.
    let held = a.clone();
    f.store
        .import_yaml("routing: {strategy: fill-first}\n", "test", "")
        .unwrap();
    assert_eq!(held.config.routing.strategy, Strategy::FillFirst);
    assert_eq!(b.config.routing.strategy, Strategy::RoundRobin);
    assert_eq!(changes.try_next().unwrap().config.routing.strategy, Strategy::FillFirst);
    // Credential commits are another domain: no runtime configuration delivery.
    f.db.save(&f.db.auth_dir().join("ordered.json"), b"{}").unwrap();
    assert!(changes.try_next().is_none());
    f.finish();
}

#[test]
fn rejected_dry_run_and_other_domain_commands_do_not_notify_configuration() {
    let f = Fixture::new();
    let (tx, rx) = mpsc::channel();
    let subscription = f
        .store
        .subscribe_configuration(move |view| {
            tx.send(view.revision).unwrap();
            Ok(())
        })
        .unwrap();
    let revision = receive(&rx);
    let before = std::fs::read(f.store.path().unwrap()).unwrap();
    assert!(f.store.import_yaml("[", "test", "").is_err());
    let op = put("setting", "routing", json!({"strategy": "fill-first"}));
    // A well-formed command whose candidate fails validation is rejected as a whole.
    let invalid = f
        .store
        .commit(&[op.clone(), put("setting", "routing2", json!({}))], "test", "", false)
        .unwrap_err();
    assert_eq!(invalid.status, 422);
    assert!(
        f.store
            .commit_if(
                std::slice::from_ref(&op),
                "test",
                "",
                false,
                Some(Precondition::Revision(0))
            )
            .is_err()
    );
    assert!(!f.store.commit_if(&[op], "test", "", true, None).unwrap().written);
    assert_eq!(std::fs::read(f.store.path().unwrap()).unwrap(), before);
    let path = f.db.auth_dir().join("grant.json");
    f.db.save(&path, b"{\n \"refresh_token\":\"R1\"\n}\n").unwrap();
    let after_grant = std::fs::read(f.store.path().unwrap()).unwrap();
    let cooling = Record {
        auth_id: "grant.json".into(),
        provider: "codex".into(),
        model: "m".into(),
        ..Default::default()
    };
    Backend::save(&*f.db, vec![cooling], std::time::SystemTime::now()).unwrap();
    let persisted = Backend::load(&*f.db).unwrap();
    assert_eq!((persisted.len(), persisted[0].model.as_str()), (1, "m"));
    assert_ne!(
        std::fs::read(f.store.path().unwrap()).unwrap(),
        after_grant,
        "the cooldown checkpoint is a real durable owner command"
    );
    assert_eq!(f.db.read(&path).unwrap().unwrap(), b"{\n \"refresh_token\":\"R1\"\n}\n");
    assert_eq!(f.store.load().unwrap().rev, revision);
    assert_eq!(f.management.published_rev(), revision);
    assert!(rx.try_recv().is_err());
    drop(subscription);
    f.finish();
}

#[test]
fn storage_faults_do_not_publish_and_retained_configuration_retries_once() {
    for (checkpoint, stage) in [
        (true, installation::Stage::BeforeReplace),
        (true, installation::Stage::AfterReplace),
        (false, installation::Stage::BeforeReplace),
        (false, installation::Stage::AfterReplace),
    ] {
        let f = Fixture::new();
        let (tx, rx) = mpsc::channel();
        let subscription = f
            .store
            .subscribe_configuration(move |view| {
                tx.send((view.revision, view.config.routing.strategy)).unwrap();
                Ok(())
            })
            .unwrap();
        let initial = receive(&rx);
        let mut watch = f.rt.subscribe_config();
        let destination = if checkpoint {
            f.checkpoint()
        } else {
            f.store.path().unwrap().to_owned()
        };
        let fault = installation::once(&destination, stage, || {
            Err(std::io::Error::other("fixture storage fault"))
        });
        assert!(
            f.store
                .import_yaml("routing: {strategy: fill-first}\n", "test", "")
                .is_err()
        );
        assert_eq!(f.store.load().unwrap().rev, initial.0);
        assert_eq!(f.rt.config().routing.strategy, Strategy::RoundRobin);
        assert_eq!(f.management.published_rev(), initial.0);
        assert!(watch.try_next().is_none());
        assert!(rx.try_recv().is_err());
        drop(fault);
        let retry = f
            .store
            .import_yaml("routing: {strategy: fill-first}\n", "test", "")
            .unwrap();
        assert_eq!(retry.written, checkpoint && stage == installation::Stage::BeforeReplace);
        assert_eq!(receive(&rx), (retry.rev, Strategy::FillFirst));
        assert!(
            rx.try_recv().is_err(),
            "pending reconciliation must dispatch once, even for a no-op retry"
        );
        assert_eq!(f.rt.config().routing.strategy, Strategy::FillFirst);
        assert_eq!(f.management.published_rev(), retry.rev);
        let copy = f.dir.join("only-copy.db");
        std::fs::copy(f.store.path().unwrap(), &copy).unwrap();
        let recovered = crate::testing::config_store(&copy).unwrap();
        assert_eq!(recovered.load().unwrap().rev, retry.rev);
        assert_eq!(recovered.load().unwrap().config.routing.strategy, Strategy::FillFirst);
        drop((recovered, subscription));
        f.finish();
    }
}

#[test]
fn readers_keep_complete_old_views_while_storage_is_blocked() {
    let f = Fixture::new();
    let held = f.rt.config();
    let before = f.store.snapshot();
    let (entered, wait) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let barrier = installation::once(&f.checkpoint(), installation::Stage::BeforeReplace, move || {
        entered.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
        Ok(())
    });
    let store = f.store.clone();
    let writer = std::thread::spawn(move || store.import_yaml("routing: {strategy: fill-first}\n", "test", ""));
    wait.recv_timeout(Duration::from_secs(10)).unwrap();
    let store = f.store.clone();
    let rt = f.rt.clone();
    let (read, completed) = mpsc::channel();
    let reader = std::thread::spawn(move || read.send((store.snapshot(), rt.config().routing.strategy)).unwrap());
    let observed = completed.recv_timeout(Duration::from_secs(2));
    // Always release/join storage, including on an oracle failure.
    release.send(()).unwrap();
    let committed = writer.join().unwrap().unwrap();
    reader.join().unwrap();
    assert_eq!(observed.unwrap(), (before, Strategy::RoundRobin));
    assert_eq!(held.routing.strategy, Strategy::RoundRobin);
    assert_eq!(f.rt.config().routing.strategy, committed.config.routing.strategy);
    drop(barrier);
    f.finish();
}

#[test]
fn callback_errors_reads_unsubscription_and_owned_followup_do_not_deadlock() {
    let store = Arc::new(ConfigStore::memory_with("server: {port: 8101}\n"));
    let weak = Arc::downgrade(&store);
    let (followup, jobs) = mpsc::channel();
    let worker_store = store.clone();
    let worker = std::thread::spawn(move || {
        jobs.recv_timeout(Duration::from_secs(10)).unwrap();
        worker_store
            .import_yaml("server: {port: 8103}\n", "test", "followup")
            .unwrap();
    });
    let failing = store
        .subscribe_configuration(|_| anyhow::bail!("fixture subscriber error"))
        .unwrap();
    let own_handle = Arc::new(Mutex::new(None::<ConfigurationSubscription>));
    let release_handle = own_handle.clone();
    let (tx, rx) = mpsc::channel();
    let subscription = store
        .subscribe_configuration(move |view| {
            let store = weak.upgrade().unwrap();
            assert_eq!(store.load().unwrap().rev, view.revision);
            if view.config.port == 8102 {
                assert!(store.import_yaml("server: {port: 8199}\n", "test", "reentry").is_err());
                release_handle.lock().unwrap().take();
                followup.send(()).unwrap();
            }
            tx.send(view.config.port).unwrap();
            Ok(())
        })
        .unwrap();
    *own_handle.lock().unwrap() = Some(subscription);
    assert_eq!(receive(&rx), 8101);
    let (all, delivered) = mpsc::channel();
    let observer = store
        .subscribe_configuration(move |view| {
            all.send((view.revision, view.config.port)).unwrap();
            Ok(())
        })
        .unwrap();
    let initial = receive(&delivered);
    let done = store.import_yaml("server: {port: 8102}\n", "test", "").unwrap();
    worker.join().unwrap();
    assert_eq!(receive(&rx), 8102);
    assert!(rx.try_recv().is_err(), "self-unsubscription excludes the later command");
    assert_eq!(receive(&delivered), (done.rev, 8102));
    assert_eq!(receive(&delivered), (done.rev + 1, 8103));
    assert!(done.rev > initial.0);
    assert_eq!(store.load().unwrap().config.port, 8103);
    drop((failing, observer));
}

#[test]
fn registering_concurrently_with_publication_has_no_version_gap() {
    for _ in 0..16 {
        let store = Arc::new(ConfigStore::memory_with("server: {port: 8111}\n"));
        let start = Arc::new(std::sync::Barrier::new(3));
        let publishing = store.clone();
        let publish_start = start.clone();
        let publisher = std::thread::spawn(move || {
            publish_start.wait();
            publishing.import_yaml("server: {port: 8112}\n", "test", "").unwrap()
        });
        let subscribing = store.clone();
        let subscribe_start = start.clone();
        let (tx, rx) = mpsc::channel();
        let subscriber = std::thread::spawn(move || {
            subscribe_start.wait();
            subscribing
                .subscribe_configuration(move |view| {
                    tx.send((view.revision, view.config.port)).unwrap();
                    Ok(())
                })
                .unwrap()
        });
        start.wait();
        let committed = publisher.join().unwrap();
        let subscription = subscriber.join().unwrap();
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            events == vec![(committed.rev, 8112)] || events == vec![(committed.rev - 1, 8111), (committed.rev, 8112)]
        );
        drop(subscription);
        store.import_yaml("server: {port: 8113}\n", "test", "").unwrap();
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn binding_refuses_volatile_ports_without_effects_but_preserves_standalone_ports() {
    let f = Fixture::new();
    let snapshot = f.rt.config();
    let (_, rules) = f.rt.request_snapshot();
    let generation = f.rt.store().snapshot();
    let mut changes = f.rt.subscribe_config();
    let next = Config::parse("routing: {strategy: fill-first}\n").unwrap();
    assert!(!f.rt.publish_config(next.clone()));
    assert!(Arc::ptr_eq(&snapshot, &f.rt.config()));
    assert!(Arc::ptr_eq(&rules, &f.rt.request_snapshot().1));
    assert_eq!(
        generation.iter().map(|c| &c.id).collect::<Vec<_>>(),
        f.rt.store().snapshot().iter().map(|c| &c.id).collect::<Vec<_>>()
    );
    assert!(changes.try_next().is_none());
    let (standalone_dir, standalone_store) = disk_config("routing: {strategy: round-robin}\n");
    let standalone = runtime("routing: {strategy: round-robin}\n", &standalone_store);
    assert!(standalone.publish_config(next));
    assert_eq!(standalone.config().routing.strategy, Strategy::FillFirst);
    drop((standalone, standalone_store));
    std::fs::remove_dir_all(standalone_dir).unwrap();
    f.finish();
}

#[test]
fn initial_binding_wins_over_a_racing_volatile_publication() {
    for _ in 0..12 {
        let (dir, store) = disk_config("routing: {strategy: fill-first}\n");
        let rt = runtime("routing: {strategy: round-robin}\n", &store);
        let mut before = rt.subscribe_config();
        assert_eq!(before.current().config.routing.strategy, Strategy::RoundRobin);
        let race = rt.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let publishing = start.clone();
        let publisher = std::thread::spawn(move || {
            publishing.wait();
            race.publish_config(Config::parse("routing: {strategy: weighted-round-robin}\n").unwrap())
        });
        start.wait();
        let management = crate::management::api::Management::new(rt.clone(), store.clone());
        publisher.join().unwrap();
        assert_eq!(rt.config().routing.strategy, Strategy::FillFirst);
        // Subscribers follow the bound view, whether the racing publication landed
        // before binding or was refused after it.
        let mut last = None;
        while let Some(change) = before.try_next() {
            last = Some(change.config.routing.strategy);
        }
        assert_eq!(last, Some(Strategy::FillFirst));
        assert_eq!(
            rt.subscribe_config().current().config.routing.strategy,
            Strategy::FillFirst
        );
        assert_eq!(
            rt.request_snapshot().0.config().routing.strategy,
            store.load().unwrap().config.routing.strategy
        );
        assert!(!rt.publish_config(Config::default()));
        drop((management, rt, store));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn resume_publishes_an_unacknowledged_checkpoint_before_initial_delivery() {
    let f = Fixture::new();
    let (tx, rx) = mpsc::channel();
    let subscription = f
        .store
        .subscribe_configuration(move |view| {
            tx.send(view.revision).unwrap();
            Ok(())
        })
        .unwrap();
    let old_revision = receive(&rx);
    let blocked = crate::testing::block_publication(f.store.path().unwrap());
    assert!(
        f.store
            .import_yaml("routing: {strategy: fill-first}\n", "test", "unacknowledged")
            .is_err()
    );
    assert!(rx.try_recv().is_err());
    drop(blocked);
    let path = f.store.path().unwrap().to_path_buf();
    let checkpoint = f.checkpoint();
    let Fixture {
        dir,
        store,
        db,
        rt,
        management,
    } = f;
    drop(subscription);
    drop((management, rt, db, store));
    assert!(
        checkpoint.exists(),
        "unresolved checkpoint survives the old owner's exit"
    );
    let resumed = crate::testing::config_store(&path).unwrap();
    let (initial, delivered) = mpsc::channel();
    let recovered_subscription = resumed
        .subscribe_configuration(move |view| {
            initial
                .send((view.change, view.revision, view.config.routing.strategy))
                .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        receive(&delivered),
        (ConfigurationChange::Initial, old_revision + 1, Strategy::FillFirst)
    );
    let copy = dir.join("resumed-copy.db");
    std::fs::copy(&path, &copy).unwrap();
    let cold = crate::testing::config_store(&copy).unwrap();
    assert_eq!(cold.load().unwrap().config.routing.strategy, Strategy::FillFirst);
    assert!(rx.try_recv().is_err(), "failed original command never reports success");
    drop((cold, recovered_subscription, resumed));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn required_runtime_views_precede_even_preexisting_change_subscribers() {
    let (dir, store) = disk_config("routing: {strategy: round-robin}\n");
    let rt = runtime("routing: {strategy: round-robin}\n", &store);
    let weak = Arc::downgrade(&rt);
    let (tx, rx) = mpsc::channel();
    let subscription = store
        .subscribe_configuration(move |view| {
            if view.change == ConfigurationChange::Committed {
                let rt = weak.upgrade().unwrap();
                assert_eq!(rt.config().routing.strategy, view.config.routing.strategy);
                assert_eq!(
                    rt.request_snapshot().0.config().routing.strategy,
                    view.config.routing.strategy
                );
                tx.send(view.revision).unwrap();
            }
            Ok(())
        })
        .unwrap();
    let management = crate::management::api::Management::new(rt.clone(), store.clone());
    let done = store
        .import_yaml("routing: {strategy: fill-first}\n", "test", "")
        .unwrap();
    assert_eq!(receive(&rx), done.rev);
    assert_eq!(management.published_rev(), done.rev);
    drop((subscription, management, rt, store));
    std::fs::remove_dir_all(dir).unwrap();
}
