//! Routing, CORS preflight and management availability.

use super::*;
use crate::management::api::{Management, Options};
use crate::management::watching;
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use std::sync::Arc;

/// A management server for one recorded scenario, its config staged from the recording.
async fn serve_scenario(scenario: &Value, yaml: &str) -> (Arc<Management>, String, tokio::task::JoinHandle<()>) {
    let store = Arc::new(ConfigStore::memory_with(yaml));
    let cfg = store.load().unwrap().config;
    let rt = crate::testing::management_runtime(
        cfg,
        vec![],
        Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
    );
    let state = Management::with_options(
        rt,
        store,
        Options {
            local_password: scenario["local_password"].as_str().unwrap_or_default().into(),
            management_password: Some(scenario["env"].as_str().unwrap_or_default().into()),
            ..Options::default()
        },
    );
    let (base, server) = super::access::serve(state.clone()).await;
    (state, base, server)
}

/// Step `i` of a scenario, with the deliberate differences from the recording applied.
fn expected_step(scenario: &Value, i: usize) -> Value {
    let name = scenario["name"].as_str().unwrap();
    let mut step = scenario["steps"][i].clone();
    if name == "local_password_only_until_reload" && i == 1 {
        assert_eq!(step["update"], scenario["yaml"]);
        assert_eq!(step["status"], 404);
        // Reimporting identical YAML creates no SQLite revision, so it
        // cannot trigger Go's former watched-file availability change.
        for key in ["status", "resp_body", "resp_headers"] {
            step[key] = scenario["steps"][0][key].clone();
        }
    }
    if name == "availability_follows_secret_across_reloads" && step["status"] == 404 {
        // Go hides management behind an empty 404 while no key exists. cooker
        // answers 403 naming CK_MANAGEMENT_PASSWORD instead: a deliberate change
        // (owner ruling 2026-11-13), so the recording is untouched and these steps
        // take the recorded 403 refusal's headers.
        let refusal = &fixture()["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "local_password_only_until_reload")
            .unwrap()["steps"][0];
        step["status"] = 403.into();
        step["resp_body"] =
            r#"{"error":"management key not set: start the server with CK_MANAGEMENT_PASSWORD"}"#.into();
        step["resp_headers"] = refusal["resp_headers"].clone();
    }
    if step["path"] == "/v0/management/unknown" {
        // Go kept this path behind its guard, whose headers it recorded. It has no route here, so
        // it is answered as the unknown path of the first step.
        step["resp_headers"] = scenario["steps"][0]["resp_headers"].clone();
    }
    if step["path"] == "/v8/management/credentials/status" && step["method"] == "PATCH" {
        // The route is `PATCH` of the credential now, behind the same guard.
        step["path"] = "/admin/v0/credentials/a.json".into();
    }
    step
}

/// What a step's answer is compared on.
struct Answered {
    status: u16,
    headers: serde_json::Map<String, Value>,
    id: Option<wreq::header::HeaderValue>,
    body: String,
}

/// Sends the step's request from its recorded peer.
async fn send_step(client: &wreq::Client, base: &str, step: &Value, at: &str) -> Answered {
    let method: wreq::Method = step["method"].as_str().unwrap().parse().unwrap();
    let mut req = client
        .request(method, format!("{base}{}", step["path"].as_str().unwrap()))
        .header("X-Test-Peer", step["remote"].as_str().unwrap());
    for (k, values) in step["headers"].as_object().into_iter().flatten() {
        for v in values.as_array().unwrap() {
            req = req.header(k.as_str(), v.as_str().unwrap());
        }
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let mut headers = serde_json::Map::new();
    for name in [
        "Content-Type",
        "Cache-Control",
        "Access-Control-Allow-Origin",
        "Access-Control-Allow-Methods",
        "Access-Control-Allow-Headers",
        "Access-Control-Expose-Headers",
        "X-Ck-Support-Plugin",
        "X-Ck-Commit",
        "X-Ck-Build-Date",
    ] {
        if let Some(v) = res.headers().get(name) {
            headers.insert(name.into(), v.to_str().unwrap().into());
        }
    }
    if res.headers().contains_key("x-ck-version") {
        headers.insert("X-Ck-Version".into(), "present".into());
    }
    assert!(!res.headers().contains_key("allow"), "{at}: gin sends no Allow");
    let id = res.headers().get("x-request-id").cloned();
    let body = res.text().await.unwrap();
    Answered {
        status,
        headers,
        id,
        body,
    }
}

/// An `/admin/` path that refused the caller, which answers in the admin error format.
fn admin_refusal(step: &Value, status: u16) -> bool {
    step["path"].as_str().unwrap().starts_with("/admin/") && matches!(status, 401 | 403)
}

/// The recorded headers as cooker sends them.
fn expected_headers(step: &Value, answer: &Answered) -> serde_json::Map<String, Value> {
    // Go's recording names the version headers X-CPA-*.
    let rename = |s: &str| {
        [
            ("X-CPA-VERSION", "X-Ck-Version"),
            ("X-CPA-COMMIT", "X-Ck-Commit"),
            ("X-CPA-BUILD-DATE", "X-Ck-Build-Date"),
            ("X-CPA-TRACE-ID", "X-Ck-Trace-Id"),
        ]
        .iter()
        .fold(s.to_owned(), |s, (old, new)| s.replace(old, new))
    };
    let without_plugin = |s: &str| s.replace(", X-CPA-SUPPORT-PLUGIN", "");
    let mut want: serde_json::Map<String, Value> = step["resp_headers"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(k, _)| k.as_str() != "X-CPA-SUPPORT-PLUGIN")
        .map(|(k, v)| {
            let v = v.as_str().map_or(v.clone(), |s| rename(&without_plugin(s)).into());
            (rename(k), v)
        })
        .collect();
    let status = answer.status;
    if admin_refusal(step, status) {
        want.insert("Content-Type".into(), "application/json".into());
        want.insert("Cache-Control".into(), "no-store".into());
    }
    // Unlike Go, the guard keeps every answer past authentication out of shared caches.
    let guard_refused = matches!(status, 401 | 403)
        && GUARD_REFUSALS
            .iter()
            .any(|m| step["resp_body"].as_str().unwrap().contains(m));
    if answer.headers.contains_key("X-Ck-Version") && !guard_refused {
        want.insert("Cache-Control".into(), "no-store".into());
    }
    want
}

#[tokio::test]
async fn go_server_routing_preflight_and_availability_replay() {
    let hash = bcrypt::hash("fake-secret", 4).unwrap();
    let client = wreq::Client::builder()
        .redirect(wreq::redirect::Policy::none())
        .build()
        .unwrap();
    let mut compared = 0;
    let mut ids = HashSet::new();
    for scenario in fixture()["routes"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let dir = std::env::temp_dir().join(format!("cooker-routes-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let yaml = |text: &str| format!("{}\n", text.replace("$HASH", &hash));
        let (state, base, server) = serve_scenario(scenario, &yaml(scenario["yaml"].as_str().unwrap())).await;
        for i in 0..scenario["steps"].as_array().unwrap().len() {
            let step = expected_step(scenario, i);
            if let Some(update) = step["update"].as_str() {
                state.config_store().import_yaml(&yaml(update), "test", "").unwrap();
                watching::reload(&state).unwrap();
            }
            let answer = send_step(&client, &base, &step, &format!("{name}[{i}]")).await;
            let (status, body) = (answer.status, answer.body.as_str());
            assert_eq!(status, step["status"], "{name}[{i}] {body}");
            if status != 200 {
                if admin_refusal(&step, status) {
                    let got = serde_json::from_str::<Value>(body).unwrap();
                    let id = own_id(answer.id.as_ref(), &mut ids);
                    let want = admin_auth_body(step["resp_body"].as_str().unwrap(), status, &id);
                    assert_eq!(got, want, "{name}[{i}]");
                } else {
                    assert_eq!(body, step["resp_body"].as_str().unwrap(), "{name}[{i}]");
                }
            }
            let want = expected_headers(&step, &answer);
            assert_eq!(
                Value::Object(answer.headers),
                Value::Object(want),
                "{name}[{i}] headers"
            );
            compared += 1;
        }
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert_eq!(compared, 19);
}
