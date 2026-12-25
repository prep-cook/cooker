//! The unmetered System One wire operation. No Chat transport or usage stream.

use crate::{
    credential::Credential,
    pipeline::bounded_reply,
    proxy::{GoClients, GoHeaders, Proxy, read_all, request_once},
};
use ck_config::Config;
use std::sync::LazyLock;

static CLIENTS: LazyLock<GoClients> = LazyLock::new(|| GoClients::new(Default::default()));

/// Read one completed score without exposing transport errors or following redirects.
/// The caller owns the deadline and cancellation for the entire exchange.
pub async fn difficulty(
    credential: &Credential,
    config: &Config,
    model: &str,
    task: &str,
    rubric: (&str, &[&str]),
    limit: usize,
) -> Option<f64> {
    let attribute = |key: &str| credential.attributes.get(key).map(|v| v.trim()).unwrap_or_default();
    let base = attribute("base_url").trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let url = format!("{base}/systemone");
    let (instructions, criteria) = rubric;
    let body = serde_json::to_vec(&serde_json::json!({
        "model": model,
        "state": {"task": task},
        "questions": {"difficulty": {"type": "score", "instructions": instructions, "criteria": criteria}},
    }))
    .ok()?;
    let mut headers = GoHeaders::new();
    headers.set("content-type", "application/json");
    headers.set("user-agent", "cooker");
    let key = attribute("api_key");
    if !key.is_empty() {
        headers.set("authorization", format!("Bearer {key}"));
    }
    let client = CLIENTS.try_get(&Proxy::effective(credential, config))?;
    let reply = request_once(&client, wreq::Method::POST, &url, headers, Some(body.into()), None)
        .await
        .ok()?;
    if reply.status != 200 {
        return None;
    }
    // Read to EOF even when the first `limit` bytes could be parsed as a complete grade.
    let body = read_all(bounded_reply(reply.body, Some(limit)), limit + 1, false)
        .await
        .ok()?;
    let result: serde_json::Value = serde_json::from_slice(&body).ok()?;
    result.pointer("/answers/difficulty/score")?.as_f64()
}
