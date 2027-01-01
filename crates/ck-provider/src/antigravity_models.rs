//! Availability and search hints come from the same response.

use super::{Duration, HashSet, ProbeError, ProbedModels};
use crate::gostr::{GoStr, trim_space};
use crate::json::{self as gj, Kind};
use crate::proxy::{self, GoHeaders};
use bytes::Bytes;

const MODELS_PATH: &str = "/v1internal:fetchAvailableModels";

pub(super) async fn probe(
    client: &wreq::Client,
    base: &str,
    token: &str,
    timeout: Duration,
) -> Result<ProbedModels, ProbeError> {
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", "application/json");
    headers.set("Authorization", format!("Bearer {token}"));
    headers.set("User-Agent", crate::antigravity_version::user_agent());
    headers.set("Connection", "close");
    let url = format!("{base}{MODELS_PATH}");
    let body = Some(Bytes::from_static(b"{}"));
    let Ok(answer) = proxy::request(client, wreq::Method::POST, &url, headers, body, Some(timeout)).await else {
        return Err(ProbeError::Transient);
    };
    if matches!(answer.status, 401 | 403) {
        return Err(ProbeError::AuthError);
    }
    let Ok(body) = proxy::read_all(answer.body, usize::MAX, false).await else {
        return Err(ProbeError::Transient);
    };
    if !(200..300).contains(&answer.status) {
        return Err(ProbeError::Transient);
    }
    parse(&body).ok_or(ProbeError::Transient)
}

pub(super) fn parse(body: &[u8]) -> Option<ProbedModels> {
    if !gj::std_valid(body) {
        return None;
    }
    let root = gj::parse(body);
    let models = root.get("models");
    if !models.is_object() {
        return None;
    }
    let mut available = HashSet::new();
    let mut populated = false;
    let mut valid = true;
    models.each(|key, value| {
        populated = true;
        valid = value.is_object();
        if valid && value.get("disabled").kind != Kind::True {
            available.insert(key.str().into_owned());
        }
        valid
    });
    if !populated || !valid {
        return None;
    }
    Some(ProbedModels {
        provider: "antigravity",
        available,
        web_search: parse_web_search_ids(&root)?,
        ..Default::default()
    })
}

/// Match search hint keys case-insensitively and let the last match win.
fn parse_web_search_ids(root: &gj::Res<'_>) -> Option<HashSet<String>> {
    let mut ids: Vec<Vec<u8>> = Vec::new();
    let mut ok = true;
    root.each(|key, value| {
        if !key.str().go_eq_fold("webSearchModelIds") {
            return true;
        }
        match value.kind {
            Kind::Null => ids.clear(),
            Kind::Json if value.is_array() => {
                ids.clear();
                for item in value.array() {
                    match item.kind {
                        Kind::String => ids.push(item.bytes().into_owned()),
                        Kind::Null => ids.push(Vec::new()),
                        _ => ok = false,
                    }
                }
            }
            _ => ok = false,
        }
        true
    });
    ok.then(|| {
        ids.iter()
            .map(|id| String::from_utf8_lossy(trim_space(id)).go_lower())
            .filter(|id| !id.is_empty())
            .collect()
    })
}
