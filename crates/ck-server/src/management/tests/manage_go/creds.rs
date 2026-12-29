//! Credential management, replayed step by step.

use super::*;

use super::replay::Replay;
use std::collections::HashMap;

const TIMES: &[&str] = &["observed_at", "created_at", "updated_at", "last_refresh", "retry_at"];

/// Per-side values that cannot match: auth indexes (path-derived), timestamps,
/// sizes (Go rewrites files with sorted keys) and the start of each window.
fn normalize(v: &Value, names: &HashMap<String, String>) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let v = match (k.as_str(), v) {
                        (t, Value::String(_)) if TIMES.contains(&t) => json!("<time>"),
                        ("size", Value::Number(_)) => json!("<size>"),
                        ("time" | "start", Value::String(_))
                            if m.contains_key("success") && m.contains_key("failed") =>
                        {
                            return ("start".to_owned(), json!("<time>"));
                        }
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

/// Compare `1.0` and `1` alike without converting integers to floats.
fn go_numbers(v: &Value) -> Value {
    match v {
        Value::Number(n) if n.is_f64() => match n.as_f64() {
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
        let scenario = &current_rotation_names(scenario);
        let mut replay = Replay::start(scenario, &hash).await;
        for (i, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let at = format!("{name}[{i}] {} {}", step["method"], step["path"]);
            let mut step = pin_pending_steps(step.clone(), name, i, &at);
            if name == "save_bytes" {
                expect_literal_numbers(&mut step, i);
            }
            let step = &current_cursor(step);
            replay.prepare(step).await;
            bytes_compared += usize::from(replay_step(&mut replay, &client, step, &at).await);
            assert_effects(&replay, step, &at);
            compared += 1;
        }
        replay.stop();
    }
    assert_eq!(compared, 186);
    eprintln!("credentials: {bytes_compared} of {compared} steps compared byte for byte");
    // The requests of the credential routes are answered under /admin/v0: `moved` compares them.
    assert_eq!(bytes_compared, 26, "steps compared byte for byte");
}

/// The recording rounded numbers when it loaded the files. Keep the original
/// literals until a request replaces them, even when the values compare equal.
fn expect_literal_numbers(step: &mut Value, i: usize) {
    let raw = step["raw_files"].as_object_mut().unwrap();
    let mut replace = |file: &str, from: &str, to: &str| {
        let text = raw[file].as_str().unwrap();
        assert!(text.contains(from), "step {i}: {file} lacks {from}");
        raw.insert(file.to_owned(), text.replacen(from, to, 1).into());
    };
    if i >= 1 {
        replace("raw-plain.json", "1.2345678901234568e+22", "12345678901234567890123");
        replace("raw-plain.json", r#""n":100"#, r#""n":1e2"#);
        replace("raw-plain.json", r#""b":1.5}"#, r#""b":1.50}"#);
    }
    if i >= 6 {
        replace("raw-same.json", r#""n":1,"#, r#""n":1.0,"#);
    }
    if i == 10 {
        replace("raw-plain.json", r#""num":1e2"#, r#""num":100"#);
    }
    if i >= 12 {
        replace("raw-reload.json", "18446744073709556000", "18446744073709553665");
    }
    if (12..=16).contains(&i) {
        replace("raw-reload.json", "9007199254740992", "9007199254740993");
    }
    if i == 13 {
        replace("raw-reload.json", r#""x":0"#, r#""x":-0"#);
    }
    if i >= 20 {
        replace("raw-up-codex.json", r#""n":1,"#, r#""n":1.0,"#);
    }
    // Headers take strings only. Exercise the same nested number under a metadata field.
    if i >= 15 {
        replace("raw-reload.json", r#""headers":"#, r#""nested":"#);
        let file = step["files"]["raw-reload.json"].as_object_mut().unwrap();
        let nested = file.remove("headers").unwrap();
        file.insert("nested".into(), nested);
        if i == 15 {
            step["body"] = step["body"].as_str().unwrap().replace("headers", "nested").into();
        }
    }
    step["files"]["raw-reload.json"]["big"] = serde_json::from_str("18446744073709553665").unwrap();
    step["files"]["raw-reload.json"]["request_retry"] = json!(9_007_199_254_740_993_u64);
}

/// The recording has a numbered rotation, which cooker's writer never makes: it is staged
/// under a rotation's name, between the other rotation and `main.log`.
fn current_rotation_names(scenario: &Value) -> Value {
    match scenario.to_string() {
        text if text.contains("main.log.1") => {
            serde_json::from_str(&text.replace("main.log.1", "main-2023-11-14T22-13-00.000.log")).unwrap()
        }
        // The others are not read again: a large float could come back one unit off.
        _ => scenario.clone(),
    }
}

/// Go's log cursor carried the mtime in seconds beside the nanoseconds; cooker's has the
/// nanoseconds alone.
fn current_cursor(mut step: Value) -> Value {
    use base64::Engine;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let Some(old) = step["response"]["next-cursor"].as_str().filter(|c| !c.is_empty()) else {
        return step;
    };
    let old = old.to_owned();
    let text = String::from_utf8(engine.decode(&old).unwrap()).unwrap();
    let start = text.find(r#""modTime":"#).unwrap();
    let end = start + text[start..].find(',').unwrap() + 1;
    let new = engine.encode(format!("{}{}", &text[..start], &text[end..]));
    if let Some(raw) = step["raw_json"].as_str() {
        step["raw_json"] = raw.replace(&old, &new).into();
    }
    step["response"]["next-cursor"] = new.into();
    step
}

/// Sends one recorded step and holds the answer to Go's; true when its bytes matched too.
async fn replay_step(replay: &mut Replay, client: &wreq::Client, step: &Value, at: &str) -> bool {
    let method: wreq::Method = step["method"].as_str().unwrap().parse().unwrap();
    let req_path = replay
        .resolve(step["path"].as_str().unwrap())
        .replace("$CURSOR", &replay.last_cursor);
    let sent = replay.resolve(step["body"].as_str().unwrap_or_default());
    let moved = moved::Server {
        base: &replay.base,
        rt: &replay.rt,
    };
    let show = |answer: &Value, go: bool| {
        let answer = answer.to_string();
        let answer = answer.replace(&replay.rt.config().auth_dir.display().to_string(), "/fixture-root/auth");
        let names = if go { &replay.go_names } else { &replay.rust_names };
        normalize(&serde_json::from_str(&answer).unwrap(), names)
    };
    let method_name = step["method"].as_str().unwrap();
    if moved::send(&moved, (method_name, &req_path), sent.clone(), step, at, show).await {
        // Uploaded credentials get indexes on both sides.
        replay.index_new();
        return false;
    }
    let (headers, body) = send_recorded(replay, client, step, (method, &req_path), &sent, at).await;
    // New credentials (uploads) get indexes on both sides.
    replay.index_new();
    match step["raw_response"].as_str() {
        Some(raw) => {
            assert_raw(&body, raw, &headers, step, at);
            false
        }
        None => assert_answer(replay, &req_path, &body, step, at),
    }
}

/// Sends a step under the path that answers it now, and returns the compared headers and
/// the body in the recording's terms.
async fn send_recorded(
    replay: &Replay,
    client: &wreq::Client,
    step: &Value,
    (method, req_path): (wreq::Method, &str),
    sent: &str,
    at: &str,
) -> (HashMap<String, String>, String) {
    let probe = step["path"] == "/requests/api-call";
    let (method, url, moved) = super::admin_v0::target(method, &replay.base, req_path);
    let mut req = client
        .request(method, url)
        .header("X-Test-Peer", "127.0.0.1:1")
        .bearer_auth("fake-secret")
        .body(recorded_body(probe, sent));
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
        .replace(&replay.rt.config().auth_dir.display().to_string(), "/fixture-root/auth")
        .replace(&replay.root.display().to_string(), "/fixture-root")
        .replace(&replay.echo_url, "$ECHO");
    let mut body = super::admin_v0::recorded(moved && !probe && step["raw_response"].is_null(), body);
    assert_eq!(status, step["status"], "{at}: {body}");
    if probe && status >= 400 {
        body = as_go_error(&body, &step["response"], at);
    }
    (headers, body)
}

/// A recorded non-JSON answer: its bytes and headers.
fn assert_raw(body: &str, raw: &str, headers: &HashMap<String, String>, step: &Value, at: &str) {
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
}

/// A recorded JSON answer; true when its bytes were compared as well.
fn assert_answer(replay: &mut Replay, req_path: &str, body: &str, step: &Value, at: &str) -> bool {
    let got: Value = serde_json::from_str(body).unwrap();
    let mut bytes_compared = false;
    // Probes use the management JSON format; compare their values and upstream wire.
    if req_path != "/requests/api-call"
        && let Some(raw) = step["raw_json"].as_str()
    {
        if got == step["response"] {
            assert_eq!(body, raw, "{at}: bytes");
            bytes_compared = true;
        }
        let go_raw: Value = serde_json::from_str(raw).unwrap();
        same_key_order(&go_raw, &got, at).unwrap();
    }
    if let Some(cursor) = got["next-cursor"].as_str().filter(|c| !c.is_empty()) {
        replay.last_cursor = cursor.to_owned();
    }
    // Log routes compare exactly: sizes, mtimes and cursors are fixed.
    if req_path.starts_with("/observability/logs") {
        assert_eq!(got, step["response"], "{at}");
    }
    let mut want = normalize(&step["response"], &replay.go_names);
    let mut got = normalize(&got, &replay.rust_names);
    // api-call relays the upstream's own Date header.
    for v in [&mut want, &mut got] {
        if let Some(h) = v.get_mut("header").and_then(Value::as_object_mut) {
            h.remove("Date");
        }
    }
    if req_path == "/observability/usage/api-keys" {
        key_by_live_index(&mut want, &replay.rt, at);
    }
    drop_later_models(&mut got);
    assert_eq!(got, want, "{at}");
    bytes_compared
}

/// Translates each Go usage identity to the corresponding live index; comparing full
/// maps detects swapped or missing counters.
fn key_by_live_index(want: &mut Value, rt: &crate::Runtime, at: &str) {
    let live = rt.store().snapshot();
    for (provider, keys) in want.as_object_mut().unwrap() {
        let mut indexed = serde_json::Map::new();
        for (key, counters) in keys.as_object().unwrap() {
            let credential = live
                .iter()
                .find(|c| {
                    let attr = |name: &str| c.attributes.get(name).map(String::as_str).unwrap_or_default();
                    let family = if attr("compat_name").is_empty() {
                        c.provider.as_str()
                    } else {
                        attr("compat_name")
                    };
                    family.eq_ignore_ascii_case(provider) && format!("{}|{}", attr("base_url"), attr("api_key")) == *key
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

/// What a step left behind: credential documents, log files and config credentials.
fn assert_effects(replay: &Replay, step: &Value, at: &str) {
    // Read the stored integers without rounding them through float64.
    let mut files = serde_json::Map::new();
    for (path, data) in replay.rt.store().credential_backend().documents().unwrap() {
        let v = serde_json::from_slice::<Value>(&data)
            .unwrap_or_else(|_| json!(format!("raw:{}", String::from_utf8_lossy(&data))));
        files.insert(path.file_name().unwrap().to_string_lossy().into_owned(), v);
    }
    assert_eq!(
        go_numbers(&Value::Object(files)),
        go_numbers(&step["files"]),
        "{at}: auth dir"
    );
    if let Some(want) = step.get("log_dir") {
        let mut logs = serde_json::Map::new();
        for entry in std::fs::read_dir(&replay.log_dir).unwrap() {
            let entry = entry.unwrap();
            let text = std::fs::read_to_string(entry.path()).unwrap();
            logs.insert(entry.file_name().to_string_lossy().into_owned(), text.into());
        }
        assert_eq!(&Value::Object(logs), want, "{at}: log dir");
    }
    for (file, raw) in step["raw_files"].as_object().into_iter().flatten() {
        let got = String::from_utf8(
            replay
                .rt
                .store()
                .credential_backend()
                .read(&replay.rt.config().auth_dir.join(file))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(Some(got.as_str()), raw.as_str(), "{at}: bytes of {file}");
    }
    // Config effects, compared through the credentials they synthesize.
    let rust_config = serde_json::to_value(replay.store.load().unwrap().config.document).unwrap();
    assert_eq!(
        config_credentials(&rust_config),
        config_credentials(&step["config"]),
        "{at}: config API keys"
    );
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
