//! The exclusive owner guard.

use super::*;

#[test]
fn exclusive_owner_cannot_be_bypassed_by_another_workspace() {
    let (dir, path) = database_path("exclusive-workspaces");
    let store = crate::testing::config_store(&path).unwrap();
    store
        .commit(&[put("setting", "server", json!({"port": 8357}))], "t", "", false)
        .unwrap();
    let published = std::fs::read(&path).unwrap();
    let error = ConfigStore::open_in(&path, true, dir.join("other-workspace"))
        .err()
        .expect("another working namespace must not bypass the published database owner");
    assert!(error.to_string().contains("already owned"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), published);
    assert_eq!(store.load().unwrap().config.port, 8357);
    drop(store);
    let next = ConfigStore::open_in(&path, true, dir.join("other-workspace")).unwrap();
    assert_eq!(next.load().unwrap().config.port, 8357);
    next.commit(&[put("setting", "server", json!({"port": 8358}))], "t", "", false)
        .unwrap();
    drop(next);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A child forked while the owner runs shares the guard's open file description
/// until it execs. Releasing the owner must not wait for that child.
#[cfg(target_os = "linux")]
#[test]
fn a_duplicated_guard_descriptor_cannot_keep_a_released_owner_locked() {
    let (dir, path) = database_path("inherited-guard");
    let store = crate::testing::config_store(&path).unwrap();
    let owners = path.parent().unwrap().join(".cooker-owners");
    let fd = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let target = std::fs::read_link(entry.path()).ok()?;
            target.starts_with(&owners).then_some(())?;
            entry.file_name().to_str()?.parse::<i32>().ok()
        })
        .next()
        .expect("the owner holds its guard open");
    // SAFETY: `store` keeps this descriptor open; it is borrowed only to duplicate it.
    let inherited = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .unwrap();
    drop(store);
    let next = ConfigStore::open_in(&path, true, dir.join("next-workspace"))
        .expect("a released owner is free while a forked child still holds its descriptor");
    drop(next);
    drop(inherited);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exclusive_owner_racing_shutdown_never_enters_before_workspace_cleanup() {
    let (dir, path) = database_path("exclusive-shutdown");
    for round in 0..4 {
        let owner = ConfigStore::open_in(&path, true, dir.join("old-workspace")).unwrap();
        owner
            .commit(
                &[put("setting", "server", json!({"port": 8600 + round * 2}))],
                "t",
                "",
                false,
            )
            .unwrap();
        let live = live_path(&owner);
        let start = Arc::new(std::sync::Barrier::new(2));
        let closing = start.clone();
        let shutdown = std::thread::spawn(move || {
            closing.wait();
            drop(owner);
        });
        start.wait();
        let contender = ConfigStore::open_in(&path, true, dir.join("new-workspace"));
        if contender.is_ok() {
            assert!(
                !live.exists(),
                "ownership must remain held until old-workspace cleanup finishes"
            );
        }
        shutdown.join().unwrap();
        let next = match contender {
            Ok(store) => store,
            Err(error) => {
                assert!(error.to_string().contains("already owned"), "{error}");
                // A refused racing opener may acquire only after shutdown joins.
                ConfigStore::open_in(&path, true, dir.join("new-workspace")).unwrap()
            }
        };
        assert_eq!(next.head().unwrap(), round * 2 + 1);
        next.commit(
            &[put("setting", "server", json!({"port": 8601 + round * 2}))],
            "t",
            "",
            false,
        )
        .unwrap();
        assert_eq!(next.head().unwrap(), round * 2 + 2);
        drop(next);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn concurrent_open_and_last_exit_never_split_the_live_database() {
    let (dir, path) = database_path("lifetime-race");
    let owner = Arc::new(crate::testing::config_store(&path).unwrap());
    let start = std::sync::Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let path = path.clone();
            let start = start.clone();
            let store = owner.clone();
            std::thread::spawn(move || {
                start.wait();
                for iteration in 0..4 {
                    assert!(crate::testing::config_store(&path).is_err(), "no competing owner");
                    store
                        .commit(
                            &[put("setting", "server", json!({"port":8400 + worker * 10 + iteration}))],
                            "t",
                            "",
                            false,
                        )
                        .unwrap();
                    assert!(live_path(&store).exists());
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(owner.head().unwrap(), 16);
    let live = live_path(&owner);
    drop(owner);
    assert!(
        !live.exists(),
        "settled owner cleans its workspace before releasing admission"
    );
    let final_store = crate::testing::config_store(&path).unwrap();
    assert_eq!(final_store.head().unwrap(), 16);
    assert_eq!(head(&Connection::open(&path).unwrap()).unwrap(), 16);
    drop(final_store);
    std::fs::remove_dir_all(dir).unwrap();
}
