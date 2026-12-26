//! Dashboard probes that are refused before any side effect.

use super::*;
use crate::management::api::{Management, Options};
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use std::sync::Arc;

/// The dashboard probes each action with input Go rejects with 400 before any
/// I/O. Implemented routes must answer exactly like Go and leave the database and the
/// cooldown state untouched; routes not built yet must stay an empty 404.
#[tokio::test]
async fn dashboard_probes_are_rejected_without_side_effects() {
    const NOT_YET: &[&str] = &[];
    let scenario = fixture()["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "dashboard_probes")
        .unwrap()
        .clone();
    let hash = bcrypt::hash("fake-secret", 4).unwrap();
    let dir = std::env::temp_dir().join(format!("cooker-probes-{}", std::process::id()));
    let auth = dir.join("fixture-root").join("auth");
    std::fs::create_dir_all(&auth).unwrap();
    for (file, body) in scenario["auth_files"].as_object().unwrap() {
        std::fs::write(auth.join(file), body.as_str().unwrap()).unwrap();
    }
    let yaml = scenario["yaml"]
        .as_str()
        .unwrap()
        .replace("$HASH", &hash)
        .replace("$AUTH", &auth.display().to_string());
    let store = Arc::new(ConfigStore::memory_with(&crate::testing::without_auth_dir(&yaml)));
    let mut cfg = store.load().unwrap().config;
    cfg.auth_dir = auth.clone();
    let rt = staged_runtime(&cfg);
    let options = Options {
        management_password: Some(String::new()),
        ..Options::default()
    };
    let before_config = store.load().unwrap().config.document;
    let (base, server) = super::access::serve(Management::with_options(rt.clone(), store.clone(), options)).await;
    let before = rt.store().credential_backend().documents().unwrap();
    let creds_before = credential_revisions(&rt);
    let client = wreq::Client::new();
    let mut implemented = 0usize;
    // The sign-ins are under `/admin/v0`, where a probe is refused as well.
    let sign_ins = [
        json!({"method": "POST", "path": "/admin/v0/credentials/imports", "body": "{}", "status": 400}),
        json!({"method": "POST", "path": "/admin/v0/sign-ins", "body": "{}", "status": 400}),
    ];
    let steps = scenario["steps"].as_array().unwrap();
    let recorded = |step: &&Value| !step["path"].as_str().unwrap().starts_with("/oauth/");
    for step in steps.iter().filter(recorded).chain(&sign_ins) {
        let at = format!("{} {}", step["method"], step["path"]);
        let request = (step["method"].as_str().unwrap(), step["path"].as_str().unwrap());
        let sent = step["body"].as_str().unwrap_or_default().to_owned();
        let moved = moved::Server { base: &base, rt: &rt };
        let as_is = |answer: &Value, _| answer.clone();
        if moved::send(&moved, request, sent, step, &at, as_is).await {
            implemented += 1;
        } else {
            probe(&client, &base, step, &at, NOT_YET, &mut implemented).await;
        }
        assert_eq!(
            rt.store().credential_backend().documents().unwrap(),
            before,
            "{at}: probe changed credential documents"
        );
        assert_eq!(
            store.load().unwrap().config.document,
            before_config,
            "{at}: probe changed config"
        );
        assert_eq!(
            credential_revisions(&rt),
            creds_before,
            "{at}: probe changed credentials"
        );
    }
    assert_eq!(implemented, 9);
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A runtime over the staged credentials, with no reachable Claude upstream.
fn staged_runtime(cfg: &Config) -> Arc<crate::Runtime> {
    crate::testing::management_runtime(
        cfg.clone(),
        credentials::load(cfg),
        Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
    )
}

/// Each running credential with its revision.
fn credential_revisions(rt: &crate::Runtime) -> Vec<(String, u64)> {
    let snapshot = rt.store().snapshot();
    snapshot.iter().map(|c| (c.id.clone(), c.revision)).collect()
}

/// Sends one probe and holds the answer to Go's.
async fn probe(client: &wreq::Client, base: &str, step: &Value, at: &str, not_yet: &[&str], implemented: &mut usize) {
    let method: wreq::Method = step["method"].as_str().unwrap().parse().unwrap();
    let probe = step["path"] == "/requests/api-call";
    let (method, url, moved) = match step["path"].as_str().unwrap() {
        path if path.starts_with("/admin/") => (method, format!("{base}{path}"), false),
        path => super::admin_v0::target(method, base, path),
    };
    let mut req = client
        .request(method, url)
        .header("X-Test-Peer", "127.0.0.1:1")
        .bearer_auth("fake-secret");
    if let Some(body) = step["body"].as_str() {
        req = req.header("Content-Type", "application/json").body(body.to_owned());
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let mut body = super::admin_v0::recorded(moved && !probe, res.text().await.unwrap());
    if probe && status >= 400 {
        body = as_go_error(&body, &step["response"], at);
    }
    let route = step["path"].as_str().unwrap().split('?').next().unwrap();
    if route.starts_with("/admin/") {
        assert_eq!(status, step["status"], "{at}: {body}");
        let answer: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(answer["errors"][0]["code"], "invalid_body", "{at}");
        *implemented += 1;
    } else if status == 404 && body.is_empty() {
        assert!(
            not_yet.contains(&route),
            "{at}: implemented routes must answer the probe"
        );
    } else {
        assert!(!not_yet.contains(&route), "{at}: now implemented; drop it from NOT_YET");
        assert_eq!(status, step["status"], "{at}: {body}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), step["response"], "{at}");
        *implemented += 1;
    }
}
