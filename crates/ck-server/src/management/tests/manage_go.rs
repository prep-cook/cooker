//! Replays expectations recorded from the pinned Go reference
//! (tests/reference/manage/main.go -> tests/fixtures/manage_go.json).
//! The recording is untouched; replay drops its `oauth.auth-dir` line (`without_auth_dir`) and
//! stages the recorded credentials in `Config::auth_dir`, since the setting no longer exists.
//! Where Go answers an empty 404 because no management key exists, replay expects
//! cooker's 403 naming CK_MANAGEMENT_PASSWORD: a deliberate divergence from Go
//! (owner ruling 2026-11-13).
//! Go also sends and exposes `X-CPA-SUPPORT-PLUGIN`; cooker has no plugins, so replay
//! drops that header from the recorded answers and from their CORS exposure list: a
//! deliberate divergence (owner ruling 2026-11-13, plugin removal).
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;

use crate::store::config_store::ConfigStore;
use ck_config::{Config, TrustedProxies};
use ck_provider::credential::{Credential, Source};
use ck_provider::credentials;
use serde_json::{Value, json};

fn fixture() -> &'static Value {
    static FIXTURE: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../../tests/fixtures/manage_go.json")).expect("fixture JSON")
    });
    &FIXTURE
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().map(|s| s.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default()
}

fn header_values<'a>(headers: &'a Value, name: &str) -> Vec<&'a [u8]> {
    let found = headers
        .as_object()
        .and_then(|headers| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)));
    let values = found.and_then(|(_, values)| values.as_array());
    values
        .into_iter()
        .flatten()
        .map(|v| v.as_str().unwrap().as_bytes())
        .collect()
}

// Access policy still follows these recordings; admin failures have a typed envelope.
/// The `error` texts of Go's `Handler.Middleware` refusals.
const GUARD_REFUSALS: [&str; 5] = [
    "missing management key",
    "invalid management key",
    "remote management disabled",
    // Also covers cooker's "management key not set: ..." refusal.
    "management key not set",
    "IP banned",
];

/// The id an `/admin/v0` answer was sent under: a UUID that no answer in `seen` had.
fn own_id(header: Option<&wreq::header::HeaderValue>, seen: &mut HashSet<String>) -> String {
    let id = header.expect("X-Request-Id").to_str().unwrap().to_owned();
    assert!(uuid::Uuid::parse_str(&id).is_ok(), "not a UUID: {id}");
    assert!(seen.insert(id.clone()), "two answers share the id {id}");
    id
}

/// Go's refusal in the admin error format, under the request's own `id`.
fn admin_auth_body(legacy: &str, status: u16, id: &str) -> Value {
    let legacy: Value = serde_json::from_str(legacy).unwrap();
    let (code, title) = if status == 401 {
        ("unauthorized", "the management key is missing or wrong")
    } else {
        ("forbidden", "management access is refused")
    };
    json!({"errors": [{"request_id": id, "code": code,
        "status": status, "title": title, "detail": legacy["error"], "links": []}]})
}

/// Go's key order (map keys sorted, struct fields as declared) against ours, wherever
/// both objects have the same keys; values may differ (times, indexes). Both sides are
/// parsed with insertion order kept.
fn same_key_order(go: &Value, rs: &Value, at: &str) -> Result<(), String> {
    match (go, rs) {
        (Value::Object(g), Value::Object(r)) => {
            let (gk, rk): (Vec<&String>, Vec<&String>) = (g.keys().collect(), r.keys().collect());
            let mut gs = gk.clone();
            let mut rsorted = rk.clone();
            gs.sort();
            rsorted.sort();
            if gs != rsorted {
                return Ok(());
            }
            if gk != rk {
                return Err(format!("{at}: key order go {gk:?} rs {rk:?}"));
            }
            for (k, v) in g {
                same_key_order(v, &r[k.as_str()], &format!("{at}.{k}"))?;
            }
            Ok(())
        }
        (Value::Array(g), Value::Array(r)) if g.len() == r.len() => {
            for (i, (gv, rv)) in g.iter().zip(r).enumerate() {
                same_key_order(gv, rv, &format!("{at}[{i}]"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[path = "manage_go/access.rs"]
mod access;
#[path = "manage_go/admin_v0.rs"]
mod admin_v0;
#[path = "manage_go/config.rs"]
mod config;
#[path = "manage_go/creds.rs"]
mod creds;
/// The api-call upstream: the same reports as `echoHandler` in the Go generator, so
/// each side records what its own client sent.
#[path = "manage_go/echo.rs"]
mod echo;
#[path = "manage_go/moved.rs"]
mod moved;
#[path = "manage_go/probes.rs"]
mod probes;
#[path = "manage_go/replay.rs"]
mod replay;
#[path = "manage_go/routes.rs"]
mod routes;
#[path = "manage_go/synthesizers.rs"]
mod synthesizers;

/// A recorded body as this server takes it: `/admin/v0` reads `auth_index` only, where Go
/// also read the camel-case spellings.
fn recorded_body(probe: bool, body: &str) -> String {
    if !probe {
        return body.to_owned();
    }
    body.replace("\"authIndex\":", "\"auth_index\":")
        .replace("\"AuthIndex\":", "\"auth_index\":")
}

/// A refusal of `/admin/v0/probes` read back as Go's `{"error": ...}`, so that the
/// recorded status and text still hold; its code is the one that text stands for.
fn as_go_error(body: &str, recorded: &Value, at: &str) -> String {
    let answer: Value = serde_json::from_str(body).unwrap();
    let error = &answer["errors"][0];
    let code = match recorded["error"].as_str().unwrap() {
        "auth token not found" | "auth credential not found for auth_index" => "probe.no_token",
        "request failed" => "request_failed",
        "invalid body" | "missing method" | "missing url" => {
            assert_eq!(error["detail"], "invalid JSON request body", "{at}: {body}");
            assert_eq!(error["code"], "invalid_body", "{at}: {body}");
            return recorded.to_string();
        }
        _ => "invalid_body",
    };
    assert_eq!(error["code"], code, "{at}: {body}");
    format!(r#"{{"error":{}}}"#, error["detail"])
}
