//! What a write may not add. A value that the reader does not refuse itself still loads from a
//! stored configuration.

use std::collections::{HashMap, HashSet};

use serde_json::Value as Json;

use super::{Fault, Kind, Resource};
use crate::{parse_duration, stream_bootstrap_timeout, usable_proxy};

/// The code of a fault for a value the server cannot use.
pub const INVALID_VALUE: &str = "invalid_value";
/// The code of a fault for a client key that another entry holds.
pub const DUPLICATE_KEY: &str = "duplicate_key";

/// Whether the server can use a value of a setting. A type the schema refuses passes here.
type Rule = fn(&Json) -> bool;

/// Each checked field outside `api-keys`: its section, its pointer there and its rule.
const SETTINGS: [(&str, &str, Rule); 8] = [
    ("requests", "/proxy-url", proxy),
    ("server", "/port", port),
    ("oauth", "/providers/codex/live-media-relay/udp-port-min", port),
    ("oauth", "/providers/codex/live-media-relay/udp-port-max", port),
    (
        "oauth",
        "/providers/antigravity/connection-pool/idle-conn-timeout",
        duration,
    ),
    ("routing", "/session-affinity-ttl", duration),
    ("routing", "/cooldown/max-trusted-cooldown", cooldown),
    ("upstream", "/codex/stream-bootstrap-timeout", bootstrap),
];

/// The text a string field takes a scalar as.
fn scalar(value: &Json) -> Option<String> {
    match value {
        Json::String(text) => Some(text.trim().to_owned()),
        Json::Number(number) => Some(number.to_string()),
        Json::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn proxy(value: &Json) -> bool {
    scalar(value).is_none_or(|text| usable_proxy(&text))
}

/// 0 is an unset port.
fn port(value: &Json) -> bool {
    value.as_f64().is_none_or(|p| (0.0..=65_535.0).contains(&p.trunc()))
}

fn duration(value: &Json) -> bool {
    scalar(value).is_none_or(|text| text.is_empty() || parse_duration(&text).is_some())
}

fn cooldown(value: &Json) -> bool {
    scalar(value).is_none_or(|text| crate::routing::readable_cooldown(&text))
}

fn bootstrap(value: &Json) -> bool {
    match value {
        Json::Null => true,
        Json::String(text) => stream_bootstrap_timeout(text).is_some(),
        _ => value
            .as_i64()
            .is_some_and(|n| stream_bootstrap_timeout(&n.to_string()).is_some()),
    }
}

/// The client keys `r` holds, as written, each with its pointer.
fn client_keys(r: &Resource) -> Vec<(String, &str)> {
    match r.kind {
        Kind::ClientKey => r
            .spec
            .get("key")
            .and_then(Json::as_str)
            .map(|key| ("/key".to_owned(), key))
            .into_iter()
            .collect(),
        Kind::Setting if r.id == "access" => (r.spec.get("control-keys").and_then(Json::as_array).into_iter())
            .flatten()
            .enumerate()
            .filter_map(|(i, entry)| Some((format!("/control-keys/{i}/key"), entry.get("key")?.as_str()?)))
            .collect(),
        _ => Vec::new(),
    }
}

/// The values of `r` that no write may add on their own: pointer, field name and value.
fn unusable(r: &Resource) -> Vec<(String, &'static str, String)> {
    let mut out = Vec::new();
    match r.kind {
        Kind::Setting => {
            for (_, pointer, rule) in SETTINGS.iter().filter(|(section, ..)| *section == r.id) {
                if let Some(value) = r.spec.pointer(pointer).filter(|value| !rule(value)) {
                    let field = pointer.rsplit('/').next().unwrap_or_default();
                    out.push(((*pointer).to_owned(), field, value.to_string()));
                }
            }
        }
        Kind::Provider => {
            let keys = r.spec.get("keys").and_then(Json::as_array).map_or(0, Vec::len);
            let pointers = (0..keys).map(|i| format!("/keys/{i}/proxy-url"));
            for pointer in std::iter::once("/proxy-url".to_owned()).chain(pointers) {
                if let Some(value) = r.spec.pointer(&pointer).filter(|value| !proxy(value)) {
                    out.push((pointer, "proxy-url", value.to_string()));
                }
            }
        }
        Kind::ClientKey | Kind::Router => {}
    }
    for (pointer, key) in client_keys(r) {
        if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
            out.push((pointer, "key", key.to_owned()));
        }
    }
    out
}

fn fault(r: &Resource, pointer: String, code: &'static str, message: &str) -> Fault {
    let mut fault = Fault::new(Some(r.key()), format!("{pointer}: {message}"));
    fault.pointer = Some(pointer);
    fault.code = Some(code);
    fault
}

/// The first client key of `next` that more entries hold than in `current`.
fn duplicate(current: &[Resource], next: &[Resource]) -> Option<Fault> {
    let count = |resources| {
        let mut counts = HashMap::<&str, usize>::new();
        for (_, key) in <[Resource]>::iter(resources).flat_map(client_keys) {
            *counts.entry(key.trim()).or_default() += 1;
        }
        counts
    };
    let (before, after) = (count(current), count(next));
    let repeated = |key: &str| {
        let now = after.get(key).copied().unwrap_or(0);
        !key.is_empty() && now > 1 && now > before.get(key).copied().unwrap_or(0)
    };
    let holders: Vec<_> = (next.iter())
        .flat_map(|r| client_keys(r).into_iter().map(move |(pointer, key)| (r, pointer, key)))
        .filter(|(_, _, key)| repeated(key.trim()))
        .collect();
    let held = |(r, pointer, key): &(&Resource, String, &str)| {
        (current.iter())
            .filter(|c| c.kind == r.kind && c.id == r.id)
            .any(|c| client_keys(c).contains(&(pointer.clone(), *key)))
    };
    let (r, pointer, _) = holders.iter().find(|holder| !held(holder)).or(holders.last())?;
    let message = "another client key entry holds the same value";
    Some(fault(r, pointer.clone(), DUPLICATE_KEY, message))
}

/// The first thing `next` would add to `current` that no write may: a value the server
/// cannot use, or a client key that another entry holds. What `current` holds passes, so a
/// configuration stored with such a value can still be edited.
pub fn refusal(current: &[Resource], next: &[Resource]) -> Option<Fault> {
    let held: HashSet<_> = (current.iter())
        .flat_map(unusable)
        .map(|(_, field, value)| (field, value))
        .collect();
    for r in next {
        for (pointer, field, value) in unusable(r) {
            if !held.contains(&(field, value)) {
                return Some(fault(r, pointer, INVALID_VALUE, "the server cannot use this value"));
            }
        }
    }
    duplicate(current, next)
}
