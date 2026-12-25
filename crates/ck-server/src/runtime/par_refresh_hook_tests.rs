//! A document written after a refresh read it is not overwritten.

use chrono::TimeDelta;

use super::BEFORE_RESTORE;
use crate::runtime::par_refresh_harness::{Disk, claude_file, prepare};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_after_the_refresh_read_the_document_is_not_overwritten() {
    let due = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(1));
    let f = Disk::new(&[("claude.json", &due)]).await;
    let path = f.dir.join("claude.json");
    let mut document = claude_file("sk-ant-oat-old-fake", "read-refresh", TimeDelta::days(30));
    f.save("claude.json", &document);
    document["refresh_token"] = "raced-refresh".into();
    let raced = serde_json::to_vec(&document).unwrap();
    BEFORE_RESTORE.lock().unwrap().push((
        path.clone(),
        Box::new({
            let (backend, path, raced) = (f.backend.clone(), path.clone(), raced.clone());
            move || backend.save(&path, &raced).unwrap()
        }),
    ));
    let error = prepare(&f.rt, "claude.json").await.unwrap_err();
    assert!(format!("{error:?}").contains("Stale"), "{error:?}");
    assert_eq!(f.backend.read(&path).unwrap().unwrap(), raced);
    assert!(f.grants().is_empty(), "a stale adoption spends no refresh token");
}
