//! Credential management, replayed step by step.

use super::*;
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;

use crate::management::api::{Management, Options};
use std::collections::HashMap;
use std::sync::Arc;

const TIMES: &[&str] = &[
    "observed_at",
    "modtime",
    "created_at",
    "updated_at",
    "last_refresh",
    "retry_at",
];

/// Per-side values that cannot match: auth indexes (path-derived), timestamps,
/// sizes (Go rewrites files with sorted keys) and local bucket labels.
fn normalize(v: &Value, names: &HashMap<String, String>) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let v = match (k.as_str(), v) {
                        (t, Value::String(_)) if TIMES.contains(&t) => json!("<time>"),
                        ("size", Value::Number(_)) => json!("<size>"),
                        ("time", Value::String(_)) => json!("<label>"),
                        ("auth_index", Value::String(s)) => {
                            json!(format!(
                                "<index:{}>",
                                names.get(s).cloned().unwrap_or_else(|| s.clone())
                            ))
                        }
                        _ => normalize(v, names),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|v| normalize(v, names)).collect()),
        other => other.clone(),
    }
}

/// Go decodes JSON numbers as float64, so `1.0` and `1` are the same value.
fn go_numbers(v: &Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9e15 => json!(f as i64),
            _ => v.clone(),
        },
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), go_numbers(v))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(go_numbers).collect()),
        other => other.clone(),
    }
}

fn config_credentials(config: &Value) -> Vec<Value> {
    let yaml = serde_yaml_ng::to_string(config).unwrap();
    let cfg = Config::parse(&yaml).unwrap();
    credentials::from_config(&cfg)
        .iter()
        .map(|c| json!({"id": c.id, "provider": c.provider, "attributes": c.attributes}))
        .collect()
}

#[tokio::test]
async fn go_credential_management_replay() {
    let hash = bcrypt::hash("fake-secret", 4).unwrap();
    let client = wreq::Client::new();
    let mut compared = 0;
    let mut bytes_compared = 0;
    for scenario in fixture()["credentials"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        // The sign-ins answer in the shape of `/admin/v0` (`api/v0/tests/sign_ins.rs`).
        if matches!(name, "dashboard_probes" | "oauth_sessions") {
            continue;
        }
        let log_files = scenario["log_files"].as_array();
        let dir = std::env::temp_dir().join(format!("cooker-creds-{name}-{}", std::process::id()));
        let root = dir.join("fixture-root");
        let auth = root.join("auth");
        std::fs::create_dir_all(&auth).unwrap();
        for (file, body) in scenario["auth_files"].as_object().unwrap() {
            std::fs::write(auth.join(file), body.as_str().unwrap()).unwrap();
        }
        let log_dir = root.join("logs");
        for file in log_files.into_iter().flatten() {
            std::fs::create_dir_all(&log_dir).unwrap();
            put_log(&log_dir, file, false);
        }
        let yaml = scenario["yaml"]
            .as_str()
            .unwrap()
            .replace("$HASH", &hash)
            .replace("$AUTH", &auth.display().to_string());
        let store = Arc::new(ConfigStore::memory_with(&crate::testing::without_auth_dir(&yaml)));
        let mut cfg = store.load().unwrap().config;
        cfg.auth_dir = auth.clone();
        let scan = credentials::scan_auth_dir(&cfg);
        let mut loaded = scan.credentials;
        loaded.extend(credentials::from_config(&cfg));
        let rt = crate::testing::management_runtime(
            cfg.clone(),
            loaded,
            Executors {
                claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
                codex: Default::default(),
                devices: Default::default(),
                openai: Default::default(),
                google: Default::default(),
            },
        );
        // As the binary records what it loaded.
        rt.store()
            .note_loaded(&rt.store().credential_backend().scan(&rt.config()).unwrap().read);
        // Runtime-only credentials, registered as the `/v1/ws` relay does.
        for id in scenario["runtime_auths"].as_array().into_iter().flatten() {
            let id = id.as_str().unwrap();
            assert!(rt.store().add_runtime(Credential::relay_session(id)));
            // Go seeds a fileless auth's index from its ID.
            let added = rt.store().get(id).unwrap();
            assert_eq!(
                json!(credentials::auth_index(&added)),
                scenario["indexes"][id],
                "{name}: auth_index"
            );
        }
        let options = Options {
            management_password: Some(String::new()),
            log_dir: Some(log_dir.clone()),
            // Go parsed log line timestamps in UTC: the generator runs with TZ=UTC.
            log_zone: chrono::FixedOffset::east_opt(0),
            ..Options::default()
        };
        // Empty retention of this scenario's own, so log downloads fall back to the recorded files.
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(root.join("observations"))
            .unwrap();
        let retention = crate::observability::capture::dispatcher::Dispatcher::fixture(&root, &rt.config());
        assert!(rt.observation.set(retention).is_ok());
        let state = Management::with_options(rt.clone(), store.clone(), options);
        let (base, server) = super::access::serve(state).await;
        // index -> name, for each side.
        let go_names: HashMap<String, String> = scenario["indexes"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(n, i)| (i.as_str().unwrap().to_owned(), n.clone()))
            .collect();
        let rust_name = |c: &ck_provider::credential::Credential| match &c.source {
            Source::File(p) => p.file_name().unwrap().to_string_lossy().into_owned(),
            Source::Config { .. } | Source::Runtime => c.id.clone(),
        };
        let mut rust_names: HashMap<String, String> = rt
            .store()
            .snapshot()
            .iter()
            .map(|c| (credentials::auth_index(c), rust_name(c)))
            .collect();
        // Go's generator keeps the last config credential it registered.
        let cfg_id = rt
            .store()
            .snapshot()
            .iter()
            .rfind(|c| matches!(c.source, Source::Config { .. }))
            .map(|c| c.id.clone())
            .unwrap_or_default();
        let (echo_url, echo_server) = if scenario["echo"] == true {
            let (url, handle) = echo::serve().await;
            (url, Some(handle))
        } else {
            ("http://echo.invalid".to_owned(), None)
        };
        let resolve = |text: &str, names: &HashMap<String, String>| {
            let mut text = text.replace("$ECHO", &echo_url).replace("$CFGID", &cfg_id);
            for (index, name) in names {
                text = text.replace(&format!("$INDEX({name})"), index);
            }
            text
        };
        let mut last_cursor = "no-cursor".to_owned();
        for (i, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let at = format!("{name}[{i}] {} {}", step["method"], step["path"]);
            let step = &pin_pending_steps(step.clone(), name, i, &at);
            if let Some(ms) = step["sleep_ms"].as_u64() {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            if let Some(file) = step.get("append_log") {
                put_log(&log_dir, file, true);
            }
            let method: wreq::Method = step["method"].as_str().unwrap().parse().unwrap();
            let req_path = resolve(step["path"].as_str().unwrap(), &rust_names).replace("$CURSOR", &last_cursor);
            let sent = resolve(step["body"].as_str().unwrap_or_default(), &rust_names);
            let moved = moved::Server { base: &base, rt: &rt };
            let show = |answer: &Value, go: bool| {
                let answer = answer.to_string();
                let answer = answer.replace(&rt.config().auth_dir.display().to_string(), "/fixture-root/auth");
                let names = if go { &go_names } else { &rust_names };
                normalize(&serde_json::from_str(&answer).unwrap(), names)
            };
            let method_name = step["method"].as_str().unwrap();
            if moved::send(&moved, (method_name, &req_path), sent.clone(), step, &at, show).await {
                // Uploaded credentials get indexes on both sides.
                for c in rt.store().snapshot().iter() {
                    rust_names
                        .entry(credentials::auth_index(c))
                        .or_insert_with(|| rust_name(c));
                }
            } else {
                let probe = step["path"] == "/requests/api-call";
                let (method, url, moved) = super::admin_v0::target(method, &base, &req_path);
                let mut req = client
                    .request(method, url)
                    .header("X-Test-Peer", "127.0.0.1:1")
                    .bearer_auth("fake-secret")
                    .body(recorded_body(probe, &sent));
                if let Some(ct) = step["content_type"].as_str() {
                    req = req.header("Content-Type", ct);
                }
                let res = req.send().await.unwrap();
                let status = res.status().as_u16();
                let headers: HashMap<String, String> = ["Content-Type", "Content-Disposition"]
                    .iter()
                    .filter_map(|h| Some((h.to_string(), res.headers().get(*h)?.to_str().ok()?.to_owned())))
                    .collect();
                let body = res
                    .text()
                    .await
                    .unwrap()
                    .replace(&rt.config().auth_dir.display().to_string(), "/fixture-root/auth")
                    .replace(&root.display().to_string(), "/fixture-root")
                    .replace(&echo_url, "$ECHO");
                let mut body = super::admin_v0::recorded(moved && !probe && step["raw_response"].is_null(), body);
                assert_eq!(status, step["status"], "{at}: {body}");
                if probe && status >= 400 {
                    body = as_go_error(&body, &step["response"], &at);
                }
                // New credentials (uploads) get indexes on both sides.
                for c in rt.store().snapshot().iter() {
                    rust_names
                        .entry(credentials::auth_index(c))
                        .or_insert_with(|| rust_name(c));
                }
                if let Some(raw) = step["raw_response"].as_str() {
                    assert_eq!(body, raw, "{at}");
                    let want = step["resp_headers"].as_object().unwrap();
                    for (h, v) in want {
                        // Go types `.log` from the host's MIME database; the fixture
                        // host (Linux) maps it to text/x-log, macOS has no entry.
                        if h == "Content-Type" && v == "text/x-log; charset=utf-8" && !cfg!(target_os = "linux") {
                            continue;
                        }
                        assert_eq!(headers.get(h).map(String::as_str), v.as_str(), "{at}: header {h}");
                    }
                } else {
                    let got: Value = serde_json::from_str(&body).unwrap();
                    // gin's exact bytes wherever the values agree exactly; key order always.
                    if let Some(raw) = step["raw_json"].as_str() {
                        // `recent_requests` labels are the last twenty 10-minute windows of
                        // the wall clock, so a response carrying them equals Go's recording
                        // only when the test runs in the window it was recorded in
                        // (api_call_and_usage[28], GET /observability/usage/api-keys, at
                        // 06:18 UTC). They are compared normalized below, never as bytes.
                        if got == step["response"] && !raw.contains(r#""recent_requests":"#) {
                            assert_eq!(body, raw, "{at}: bytes");
                            bytes_compared += 1;
                        }
                        let go_raw: Value = serde_json::from_str(raw).unwrap();
                        same_key_order(&go_raw, &got, &at).unwrap();
                    }
                    if let Some(cursor) = got["next-cursor"].as_str().filter(|c| !c.is_empty()) {
                        last_cursor = cursor.to_owned();
                    }
                    // Log routes compare exactly: sizes, mtimes and cursors are fixed.
                    if req_path.starts_with("/observability/logs") {
                        assert_eq!(got, step["response"], "{at}");
                    }
                    let mut want = normalize(&step["response"], &go_names);
                    let mut got = normalize(&got, &rust_names);
                    // api-call relays the upstream's own Date header.
                    for v in [&mut want, &mut got] {
                        if let Some(h) = v.get_mut("header").and_then(Value::as_object_mut) {
                            h.remove("Date");
                        }
                    }
                    if req_path == "/observability/usage/api-keys" {
                        // Translate each Go identity to the corresponding live index;
                        // comparing full maps detects swapped or missing counters.
                        let live = rt.store().snapshot();
                        for (provider, keys) in want.as_object_mut().unwrap() {
                            let mut indexed = serde_json::Map::new();
                            for (key, counters) in keys.as_object().unwrap() {
                                let credential = live
                                    .iter()
                                    .find(|c| {
                                        let attr =
                                            |name: &str| c.attributes.get(name).map(String::as_str).unwrap_or_default();
                                        let family = if attr("compat_name").is_empty() {
                                            c.provider.as_str()
                                        } else {
                                            attr("compat_name")
                                        };
                                        family.eq_ignore_ascii_case(provider)
                                            && format!("{}|{}", attr("base_url"), attr("api_key")) == *key
                                    })
                                    .unwrap_or_else(|| panic!("{at}: usage identity has no live credential"));
                                assert!(
                                    indexed
                                        .insert(credentials::auth_index(credential), counters.clone())
                                        .is_none()
                                );
                            }
                            *keys = Value::Object(indexed);
                        }
                    }
                    drop_later_models(&mut got);
                    assert_eq!(got, want, "{at}");
                }
            }
            // Canonical credential documents, read as Go's float64 JSON values.
            let mut files = serde_json::Map::new();
            for (path, data) in rt.store().credential_backend().documents().unwrap() {
                let v = ck_provider::json::GoValue::parse_f64(&data)
                    .and_then(|v| serde_json::from_slice::<Value>(&v.marshal()).ok())
                    .unwrap_or_else(|| json!(format!("raw:{}", String::from_utf8_lossy(&data))));
                files.insert(path.file_name().unwrap().to_string_lossy().into_owned(), v);
            }
            assert_eq!(
                go_numbers(&Value::Object(files)),
                go_numbers(&step["files"]),
                "{at}: auth dir"
            );
            if let Some(want) = step.get("log_dir") {
                let mut logs = serde_json::Map::new();
                for entry in std::fs::read_dir(&log_dir).unwrap() {
                    let entry = entry.unwrap();
                    let text = std::fs::read_to_string(entry.path()).unwrap();
                    logs.insert(entry.file_name().to_string_lossy().into_owned(), text.into());
                }
                assert_eq!(&Value::Object(logs), want, "{at}: log dir");
            }
            for (file, raw) in step["raw_files"].as_object().into_iter().flatten() {
                let got = String::from_utf8(
                    rt.store()
                        .credential_backend()
                        .read(&rt.config().auth_dir.join(file))
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(Some(got.as_str()), raw.as_str(), "{at}: bytes of {file}");
            }
            // Config effects, compared through the credentials they synthesize.
            let rust_config = serde_json::to_value(store.load().unwrap().config.document).unwrap();
            assert_eq!(
                config_credentials(&rust_config),
                config_credentials(&step["config"]),
                "{at}: config API keys"
            );
            compared += 1;
        }
        server.abort();
        if let Some(echo) = echo_server {
            echo.abort();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert_eq!(compared, 186);
    eprintln!("credentials: {bytes_compared} of {compared} steps compared byte for byte");
    // The requests of the credential routes are answered under /admin/v0: `moved` compares them.
    assert_eq!(bytes_compared, 42, "steps compared byte for byte");
}

/// Pending v8.0.35 drift outside the config saver. Each pin names its scenario and
/// steps, asserts Go's recorded value there, then expects cooker's current
/// (6fecc6e) value in just the differing fields, so porting the change, or losing
/// the old behaviour some other way, fails here until the pin is removed.
fn pin_pending_steps(mut step: Value, name: &str, i: usize, at: &str) -> Value {
    let inventory = name == "credential_inventory_and_edits";
    // Each pin is keyed by step index; the request it expects keeps a re-record
    // from shifting it onto another step.
    let request = |method: &str, path: &str, body_name: Option<&str>| {
        assert_eq!(
            (step["method"].as_str(), step["path"].as_str()),
            (Some(method), Some(path)),
            "{at}"
        );
        if let Some(want) = body_name {
            let body: Value = serde_json::from_str(step["body"].as_str().unwrap()).unwrap();
            assert_eq!(body["name"], want, "{at}");
        }
    };
    match (inventory, i) {
        // The edits that first touch each codex file, and the last step.
        (true, 19) => request("PATCH", "/credentials/fields", Some("codex-b.json")),
        (true, 73) => request("PATCH", "/credentials/fields", Some("retype.json")),
        (true, 88) => request("GET", "/credentials", None),
        (true, 0) => request("GET", "/credentials", None),
        (true, 1) => request("GET", "/credentials?name=claude-a.json", None),
        _ => {}
    }
    match (name, i) {
        ("runtime_credentials", 4) => request("GET", "/credentials/models?name=aistudio-0123456789abcdef", None),
        ("runtime_credentials", 6) => request("POST", "/routing/cooldown/reset", None),
        _ => {}
    }
    // Unlike Go, which lists none while `request-log` is on, the files on disk are listed.
    if (name, i) == ("logs_enabled", 12) {
        request("GET", "/observability/logs/errors", None);
        assert_eq!(step["response"], json!({"files": []}), "{at}");
        let listed =
            r#"{"files":[{"name":"error-v1-chat-2026-01-01T000000-aaaa1111.log","size":31,"modified":1700000010}]}"#;
        step["response"] = serde_json::from_str(listed).unwrap();
        step["raw_json"] = json!(listed);
    }
    // Preserve Go's recorded lock-file pins, then compare only canonical JSON
    // documents: SQLite never imports readme files or persists lock sidecars.
    if let Some(files) = step["files"].as_object_mut() {
        let mut locks: Vec<&str> = Vec::new();
        if inventory && (19..=88).contains(&i) {
            locks.push("codex-b.json.lock");
        }
        if inventory && (73..=88).contains(&i) {
            locks.push("retype.json.lock");
        }
        if name == "save_bytes" && i >= 5 {
            locks.push("raw-codex-blank.json.lock");
        }
        if name == "save_bytes" && i >= 3 {
            locks.push("raw-codex.json.lock");
        }
        // Codex uploads: saved under the lock of the file they wrote.
        for (step, lock) in [
            (22, "raw-up-codex-off.json.lock"),
            (21, "raw-up-codex-same.json.lock"),
            (20, "raw-up-codex.json.lock"),
        ] {
            if name == "save_bytes" && i >= step {
                locks.push(lock);
            }
        }
        let mut recorded: Vec<String> = files.keys().filter(|f| f.ends_with(".lock")).cloned().collect();
        recorded.sort();
        assert_eq!(recorded, locks, "{at}: Go's lock files");
        for lock in locks {
            assert_eq!(files[lock], json!("raw:"), "{at}: {lock}");
        }
        files.retain(|name, _| name.ends_with(".json"));
    }
    step
}

/// Writes or appends a fixture log file and sets Go's fixed mtime
/// (`logEpoch + mtime` seconds).
fn put_log(dir: &std::path::Path, file: &Value, append: bool) {
    use std::io::Write;
    let path = dir.join(file["name"].as_str().unwrap());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(&path)
        .unwrap();
    f.write_all(file["text"].as_str().unwrap().as_bytes()).unwrap();
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + file["mtime"].as_u64().unwrap());
    f.set_modified(at).unwrap();
}

/// Removes the catalog entries the Go recording predates from every list of models or model ids.
pub(super) fn drop_later_models(value: &mut Value) {
    const LATER: [&str; 16] = [
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-image-2.6",
        "gpt-image-2.6-flare",
        "gpt-image-2.6-sunburst",
        "claude-fable-5-2",
        "gpt-6-chat-thinking",
        "gpt-6.1-terra",
        "gpt-6.3-astra",
        "gemini-nano-banana-3",
        "gemini-omni-1.2-flash",
        "gemini-4-argon",
        "gemini-4-carbon",
        "gemini-4-hydrogen",
    ];
    match value {
        Value::Array(list) => {
            for later in LATER {
                let before = list.len();
                list.retain(|m| m["id"] != later && *m != later);
                assert!(before - list.len() <= 1, "{later} is listed twice");
            }
            list.iter_mut().for_each(drop_later_models);
        }
        Value::Object(map) => map.values_mut().for_each(drop_later_models),
        _ => {}
    }
}
