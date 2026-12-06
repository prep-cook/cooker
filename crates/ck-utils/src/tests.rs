// Failure-injection tests adapted from prep-cook/cooker 546ca49d
// crates/ck-server/src/store/config_store/published.rs (installation_effects stages) and
// crates/ck-server/src/store/credential_store.rs (save_replaces_fifo_symlink_without_reading_target).

use super::effects::{self, Stage};
use super::*;
use serde::Deserialize;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Value {
    n: u64,
}

fn directory() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::Builder::new().prefix("ck-utils-").tempdir().unwrap();
    let directory = root.path().join("data");
    (root, directory)
}

fn temporaries(directory: &Path) -> Vec<String> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".tmp"))
        .collect()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).unwrap().ino()
}

#[test]
fn a_missing_file_loads_as_none_and_a_save_round_trips() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    assert_eq!(file.load::<Value>().unwrap(), None);
    file.save(&Value { n: 93 }).unwrap();
    assert_eq!(file.load::<Value>().unwrap(), Some(Value { n: 93 }));
    assert_eq!(file.path(), directory.canonicalize().unwrap().join("quota.json"));
    assert!(temporaries(&directory).is_empty());
}

#[cfg(unix)]
#[test]
fn the_directory_and_files_are_private() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    file.save(&Value { n: 1 }).unwrap();
    assert_eq!(mode(&directory), 0o700);
    assert_eq!(mode(&directory.join("quota.json")), 0o600);
    assert_eq!(mode(&directory.join("quota.json.lock")), 0o600);
}

#[test]
fn save_syncs_the_file_then_renames_then_syncs_the_directory() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    effects::take();
    file.save(&Value { n: 1 }).unwrap();
    assert_eq!(
        effects::take(),
        [Stage::Write, Stage::SyncFile, Stage::Rename, Stage::SyncDirectory]
    );
}

#[test]
fn every_failing_stage_is_an_error_and_leaves_no_temporary_file() {
    for stage in [Stage::Write, Stage::SyncFile, Stage::Rename, Stage::SyncDirectory] {
        let (_root, directory) = directory();
        let file = JsonFile::open(&directory, "quota.json").unwrap();
        file.save(&Value { n: 1 }).unwrap();
        effects::fail_at(stage);
        let error = file
            .save(&Value { n: 2 })
            .expect_err("an injected failure must be returned");
        effects::fail_at_none();
        assert_eq!(error.kind(), io::ErrorKind::Other, "{stage:?}");
        assert!(temporaries(&directory).is_empty(), "{stage:?}");
        // Before the rename the old image stays; a failed directory sync follows a rename.
        let expected = if stage == Stage::SyncDirectory { 2 } else { 1 };
        assert_eq!(file.load::<Value>().unwrap(), Some(Value { n: expected }), "{stage:?}");
    }
}

#[cfg(unix)]
#[test]
fn the_lock_inode_never_changes_while_the_file_is_replaced() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    let lock = inode(&directory.join("quota.json.lock"));
    let mut targets = Vec::new();
    for n in 0..5 {
        file.save(&Value { n }).unwrap();
        assert_eq!(inode(&directory.join("quota.json.lock")), lock);
        targets.push(inode(&directory.join("quota.json")));
    }
    targets.dedup();
    assert_eq!(targets.len(), 5, "each save replaces the JSON file's inode");
}

#[test]
fn a_second_owner_is_refused_until_the_first_is_dropped() {
    let (_root, directory) = directory();
    let first = JsonFile::open(&directory, "quota.json").unwrap();
    let error = JsonFile::open(&directory, "quota.json").expect_err("second owner");
    assert_eq!(error.kind(), io::ErrorKind::ResourceBusy);
    assert!(error.get_ref().is_some_and(|inner| inner.is::<AlreadyOwned>()));
    drop(first);
    JsonFile::open(&directory, "quota.json").unwrap();
}

#[test]
fn a_file_that_does_not_decode_is_invalid_data() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    std::fs::write(directory.join("quota.json"), b"{\"n\": ").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        directory.join("quota.json"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    assert_eq!(file.load::<Value>().unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[cfg(unix)]
#[test]
fn a_fifo_in_place_of_the_file_is_refused_without_blocking() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    let fifo = std::ffi::CString::new(directory.join("quota.json").into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path; mkfifo touches no other memory.
    assert_eq!(
        unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) },
        0,
        "{}",
        io::Error::last_os_error()
    );
    let (sender, receiver) = std::sync::mpsc::channel();
    // A regression blocks in open(2) forever; the thread is abandoned and the test fails.
    std::thread::spawn(move || {
        let _ = sender.send(file.load::<Value>().map(|_| ()).map_err(|error| error.kind()));
    });
    let loaded = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("load must not block on a FIFO");
    assert_eq!(loaded, Err(io::ErrorKind::PermissionDenied));
}

#[cfg(unix)]
#[test]
fn a_file_readable_by_others_is_refused() {
    let (_root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    file.save(&Value { n: 1 }).unwrap();
    let path = directory.join("quota.json");
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    assert_eq!(
        file.load::<Value>().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_file_is_replaced_without_following_it_and_never_loaded() {
    let (root, directory) = directory();
    let file = JsonFile::open(&directory, "quota.json").unwrap();
    let outside = root.path().join("outside.json");
    std::fs::write(&outside, b"{\"n\": 5}").unwrap();
    std::os::unix::fs::symlink(&outside, directory.join("quota.json")).unwrap();
    assert!(file.load::<Value>().is_err(), "a symlink is never read");
    file.save(&Value { n: 6 }).unwrap();
    assert_eq!(
        std::fs::read(&outside).unwrap(),
        b"{\"n\": 5}",
        "the link target is untouched"
    );
    assert!(
        std::fs::symlink_metadata(directory.join("quota.json"))
            .unwrap()
            .is_file()
    );
    assert_eq!(file.load::<Value>().unwrap(), Some(Value { n: 6 }));
}

#[cfg(unix)]
#[test]
fn a_symlinked_directory_is_refused() {
    let (root, directory) = directory();
    let real = root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &directory).unwrap();
    assert_eq!(
        JsonFile::open(&directory, "quota.json").unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}
