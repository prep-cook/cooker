//! The recorded Go steps whose routes moved to `/admin/v0`: each is sent to its new route,
//! and the answer is put back into the recorded shape before it is compared.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// The method and URL a recorded step is sent to, and whether its route moved.
pub(super) fn target(method: wreq::Method, base: &str, path: &str) -> (wreq::Method, String, bool) {
    match moved(&method, path) {
        Some((method, path)) => (method, format!("{base}{path}"), true),
        None => (method, format!("{base}/v8/management{path}"), false),
    }
}

/// The method and path that took the place of the recorded `path`.
fn moved(method: &wreq::Method, path: &str) -> Option<(wreq::Method, String)> {
    if path == "/requests/api-call" {
        return Some((method.clone(), "/admin/v0/probes".into()));
    }
    let rest = path.strip_prefix("/observability/")?;
    if rest == "usage/api-keys" {
        return Some((method.clone(), "/admin/v0/usage/upstream-keys".into()));
    }
    if let Some(query) = rest.strip_prefix("usage/queue") {
        return Some((wreq::Method::POST, format!("/admin/v0/usage/queue/drain{query}")));
    }
    rest.starts_with("logs").then(|| {
        (
            method.clone(),
            format!("/admin/v0/{}", rest.replace("cursor=", "marker=")),
        )
    })
}

/// The `answer` to a step as Go wrote it: the JSON of a moved route in the recorded shape,
/// anything else as it is.
pub(super) fn recorded(moved: bool, answer: String) -> String {
    if !moved {
        return answer;
    }
    let answer: Value = serde_json::from_str(&answer).unwrap();
    let go = if let Some(error) = answer.get("errors") {
        json!({"error": error[0]["detail"]})
    } else if answer.get("lines").is_some() {
        lines(&answer)
    } else if let Some(records) = answer.get("records") {
        records.clone()
    } else if let Some(keys) = answer["upstream_keys"].as_array() {
        upstream_keys(keys)
    } else if let Some(files) = answer.get("files") {
        json!({"files": files})
    } else {
        // A Go map: its keys are written sorted.
        let cleared: BTreeMap<String, Value> = serde_json::from_value(answer).unwrap();
        return serde_json::to_string(&cleared).unwrap();
    };
    serde_json::to_string(&go).unwrap()
}

fn lines(answer: &Value) -> Value {
    let marker = answer["links"][0]["href"].as_str().and_then(|href| {
        let (_, query) = href.split_once('?')?;
        url::form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "marker")
    });
    let mut go = serde_json::Map::new();
    if answer["marker_reset"] == true {
        go.insert("cursor-reset".into(), true.into());
    }
    go.insert("latest-timestamp".into(), answer["latest_timestamp"].clone());
    go.insert("line-count".into(), answer["line_count"].clone());
    go.insert("lines".into(), answer["lines"].clone());
    let marker = marker.map(|(_, value)| value.into_owned()).unwrap_or_default();
    go.insert("next-cursor".into(), marker.into());
    Value::Object(go)
}

fn upstream_keys(keys: &[Value]) -> Value {
    let mut go: BTreeMap<&str, BTreeMap<&str, Value>> = BTreeMap::new();
    for key in keys {
        let counts = json!({"success": key["success"], "failed": key["failed"],
            "recent_requests": key["recent_requests"]});
        let of_provider = go.entry(key["provider"].as_str().unwrap()).or_default();
        of_provider.insert(key["auth_index"].as_str().unwrap(), counts);
    }
    serde_json::to_value(go).unwrap()
}
