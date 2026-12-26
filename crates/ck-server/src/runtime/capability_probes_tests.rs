//! Which logins of the credential set are probed, and when their mark goes.

use std::time::Duration;

use ck_provider::credential::Credential;
use ck_provider::registry::dynamic;
use serde_json::json;

use crate::Runtime;
use crate::testing::mock::Mock;

/// The pinned catalog does not mark it as searching the web.
const MODEL: &str = "claude-sonnet-4-6";

/// A login on `mock`, as its file is read. The probe's marks are process-wide, so each has
/// a name of its own.
fn login(rt: &Runtime, mock: &Mock) -> Credential {
    let config = rt.config();
    let path = config.auth_dir.join(format!("probe-{}.json", uuid::Uuid::new_v4()));
    let document = json!({"type": "antigravity", "access_token": "fake-access", "project_id": "p",
        "expired": "2099-01-01T00:00:00Z", "base_url": mock.base_url()});
    let bytes = document.to_string();
    let read = ck_provider::credentials::from_file(&config, &config.auth_dir, &path, bytes.as_bytes());
    read.unwrap().unwrap()
}

/// Whether the registry serves web search for the login `id`.
fn serves_search(rt: &Runtime, id: &str) -> bool {
    let model = rt.registry().client_model(id, MODEL);
    model.is_some_and(|m| m.supports_web_search)
}

/// Whether `login`, enabled, would still register with web search.
fn marked(rt: &Runtime, login: &Credential) -> bool {
    let mut login = login.clone();
    login.disabled = false;
    let models = dynamic::models_for(&rt.config(), &Default::default(), &login, 0);
    models.iter().any(|m| m.id == MODEL && m.supports_web_search)
}

async fn until(done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the probe never landed");
}

#[tokio::test]
async fn logins_are_probed_at_start_and_once_enabled_and_lose_the_mark_when_removed() {
    let rt = crate::testing::runtime("").await;
    let (on, off) = (Mock::start(Vec::new()), Mock::start(Vec::new()));
    on.searchable(&[MODEL]);
    off.searchable(&[MODEL]);
    let kept = login(&rt, &on);
    let mut toggled = login(&rt, &off);
    toggled.disabled = true;
    rt.store().reconcile(vec![toggled.clone(), kept.clone()]);
    // Builds and caches the registry before any probe has answered.
    assert!(!serves_search(&rt, &kept.id));
    rt.start_capability_probes();
    until(|| serves_search(&rt, &kept.id)).await;
    assert!(off.probes().is_empty(), "a disabled login was probed");

    toggled.disabled = false;
    rt.store().reconcile(vec![toggled.clone(), kept.clone()]);
    until(|| serves_search(&rt, &toggled.id)).await;
    assert_eq!(off.probes().len(), 1);

    rt.store().reconcile(vec![kept.clone()]);
    until(|| !marked(&rt, &toggled)).await;
    assert!(marked(&rt, &kept));
    tokio::time::timeout(Duration::from_secs(10), rt.finish_shutdown())
        .await
        .expect("the watcher ends with the runtime")
        .unwrap();
}
