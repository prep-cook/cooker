//! Content-free measurements of the final Messages payload. This module never edits
//! the wire body or sends a token-count request.

use std::collections::VecDeque;
use std::sync::OnceLock;

use crate::exec::{CacheBreakpoint, CacheFingerprint, ClaudeCacheTelemetry};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Ctx, Input, Prepared, alias, detect, identity, session, signals};

/// Anthropic refuses a request with more explicit breakpoints, and each recorded one
/// copies its lookback, which one long tool run makes as large as the request.
const MAX_BREAKPOINTS: usize = 4;

fn hash(secret: &str, domain: &str, value: &str) -> String {
    session::hex(&alias::digest(secret, &format!("cache-telemetry-{domain}"), value))
}

fn identifier(secret: &str, domain: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    hash(secret, domain, value)
}

fn snapshot(secret: &str, hasher: &Sha256, bytes: usize) -> CacheFingerprint {
    CacheFingerprint {
        hash: hash(secret, "content", &session::hex(&hasher.clone().finalize())),
        bytes,
    }
}

fn contains_media(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            matches!(
                fields.get("type").and_then(Value::as_str),
                Some("image" | "document" | "audio" | "video")
            ) || fields.values().any(contains_media)
        }
        Value::Array(values) => values.iter().any(contains_media),
        _ => false,
    }
}

pub(super) fn collect(ctx: &Ctx<'_>, req: &Input<'_>, prepared: &Prepared) -> Option<ClaudeCacheTelemetry> {
    // Never export a credential verifier, including a key-derived credential ID,
    // wire identity or aliased tool name. A process-local secret also keys content
    // hashes. Restarts begin a new observation epoch; no secret is persisted/logged.
    // ponytail: process-local identity; persist a private installation key only
    // if the study later needs joins across restarts.
    static SECRET: OnceLock<Option<String>> = OnceLock::new();
    let secret = SECRET
        .get_or_init(|| {
            let mut bytes = [0; 32];
            getrandom::fill(&mut bytes).ok()?;
            Some(session::hex(&bytes))
        })
        .as_ref()?;
    let mut root: Value = serde_json::from_str(&prepared.body).ok()?;
    let mut telemetry = request_details(secret, ctx, req, prepared, &root)?;
    let mut prefix = Sha256::new();
    prefix.update(b"cpa:claude-prefix:v1\0");
    // These modes can invalidate reuse even when tools/system/history match.
    for key in [
        "model",
        "thinking",
        "output_config",
        "tool_choice",
        "context_management",
        "speed",
        "service_tier",
    ] {
        prefix.update(key.as_bytes());
        prefix.update(serde_json::to_vec(&root[key]).ok()?);
    }
    prefix.update(serde_json::to_vec(&telemetry.betas).ok()?);
    breakpoints(secret, &mut root, prefix, &mut telemetry)?;
    Some(telemetry)
}

fn request_details(
    secret: &str,
    ctx: &Ctx<'_>,
    req: &Input<'_>,
    prepared: &Prepared,
    root: &Value,
) -> Option<ClaudeCacheTelemetry> {
    let string = |key: &str| root[key].as_str().unwrap_or_default().to_owned();
    let mut betas: Vec<String> = prepared
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
        .flat_map(|(_, v)| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
        .collect();
    betas.sort();
    betas.dedup();
    let kind = if signals::subagent(req.headers, &prepared.body) {
        "subagent"
    } else if signals::probe_or_helper(&prepared.body)
        || detect::detect(req.headers, &prepared.body, false, &ctx.settings).helper_profile
    {
        "helper"
    } else {
        "main"
    };
    let retry = detect::header(req.headers, "x-stainless-retry-count")
        .parse::<usize>()
        .unwrap_or(0)
        > 0;
    let (session_hash, account_hash, scope_hash) = scope(secret, ctx, req, prepared, root)?;
    Some(ClaudeCacheTelemetry {
        schema_version: 2,
        session_hash,
        account_hash,
        scope_hash,
        model: string("model"),
        thinking_type: root["thinking"]["type"].as_str().unwrap_or_default().to_owned(),
        thinking_budget: root["thinking"]["budget_tokens"].as_i64(),
        thinking_hash: hash(secret, "thinking", &serde_json::to_string(&root["thinking"]).ok()?),
        effort: root["output_config"]["effort"].as_str().unwrap_or_default().to_owned(),
        betas,
        speed: if prepared.fast { "fast".into() } else { string("speed") },
        service_tier: string("service_tier"),
        request_type: if retry { "retry".into() } else { kind.into() },
        base_request_type: kind.into(),
        ..Default::default()
    })
}

fn scope(
    secret: &str,
    ctx: &Ctx<'_>,
    req: &Input<'_>,
    prepared: &Prepared,
    root: &Value,
) -> Option<(String, String, String)> {
    let user = if let Some(user) = root["metadata"]["user_id"].as_str() {
        serde_json::from_str::<Value>(user).unwrap_or(Value::Null)
    } else {
        root["metadata"]["user_id"].clone()
    };
    // The selected credential owns account identity. Caller-supplied metadata on
    // an API-key request must not masquerade as another upstream account.
    let account = identity::account_uuid(ctx.credential);
    let account = if account.is_empty() {
        &ctx.credential.id
    } else {
        &account
    };
    let account_hash = identifier(secret, "account", account);
    let session_id = user["session_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| req.session.map(str::to_owned))
        .unwrap_or_default();
    // Scope includes routing and caller isolation, but stores none of those values.
    let workspace: Vec<_> = prepared
        .headers
        .iter()
        .filter(|(k, _)| {
            ["anthropic-organization-id", "anthropic-project-id", "x-workspace-id"]
                .iter()
                .any(|name| k.eq_ignore_ascii_case(name))
        })
        .collect();
    let scope_hash = hash(
        secret,
        "scope",
        &serde_json::to_string(&(
            &account_hash,
            &ctx.base_url,
            req.principal,
            &user["account_uuid"],
            workspace,
        ))
        .ok()?,
    );
    Some((identifier(secret, "session", &session_id), account_hash, scope_hash))
}

fn section_blocks<'a>(root: &'a mut Value, section: &str) -> Vec<(String, String, &'a mut Value)> {
    let mut blocks = Vec::new();
    let value = root.get_mut(section);
    if let Some(value) = value {
        if section == "messages" {
            if let Some(messages) = value.as_array_mut() {
                for (m, message) in messages.iter_mut().enumerate() {
                    let role = message["role"].as_str().unwrap_or_default().to_owned();
                    if let Some(content) = message.get_mut("content") {
                        match content {
                            Value::Array(parts) => {
                                for (i, part) in parts.iter_mut().enumerate() {
                                    blocks.push((format!("messages.{m}.content.{i}"), role.clone(), part));
                                }
                            }
                            part => blocks.push((format!("messages.{m}.content"), role, part)),
                        }
                    }
                }
            }
        } else {
            match value {
                Value::Array(parts) => {
                    for (i, part) in parts.iter_mut().enumerate() {
                        blocks.push((format!("{section}.{i}"), String::new(), part));
                    }
                }
                part => blocks.push((section.into(), String::new(), part)),
            }
        }
    }
    blocks
}

fn automatic_target(block: &Value) -> bool {
    match block {
        Value::String(text) => !text.is_empty(),
        _ => match block["type"].as_str() {
            Some("thinking" | "redacted_thinking") => false,
            Some("text") => block["text"].as_str().is_some_and(|text| !text.is_empty()),
            _ => true,
        },
    }
}

fn remember(
    recent: &mut VecDeque<Vec<CacheFingerprint>>,
    previous_group: &mut Option<(String, String)>,
    path: &str,
    block: &Value,
    current: &CacheFingerprint,
) -> Option<()> {
    // Anthropic checks 20 positions including the breakpoint. A parallel
    // run shares one position; keep its boundaries for explicit mid-run writes.
    let group = block["type"]
        .as_str()
        .filter(|kind| matches!(*kind, "tool_use" | "tool_result"))
        .map(|kind| {
            (
                path.split(".content").next().unwrap_or(path).to_owned(),
                kind.to_owned(),
            )
        });
    if group.is_none() || group != *previous_group {
        recent.push_back(Vec::new());
        if recent.len() > 20 {
            recent.pop_front();
        }
    }
    *previous_group = group;
    recent.back_mut()?.push(current.clone());
    Some(())
}

fn record_explicit(
    telemetry: &mut ClaudeCacheTelemetry,
    path: &str,
    control: Option<&Value>,
    current: &CacheFingerprint,
    recent: &VecDeque<Vec<CacheFingerprint>>,
    automatic_target: bool,
) -> Vec<CacheFingerprint> {
    let spare = telemetry.breakpoints.len() < MAX_BREAKPOINTS;
    let lookback = if spare && control.is_some() || automatic_target {
        let mut positions: Vec<_> = recent.iter().flatten().cloned().collect();
        positions.pop(); // The current boundary is already in `prefix`.
        positions
    } else {
        Vec::new()
    };
    if spare && let Some(control) = control {
        telemetry.breakpoints.push(CacheBreakpoint {
            path: path.to_owned(),
            ttl: control["ttl"].as_str().unwrap_or("5m").into(),
            prefix: current.clone(),
            lookback: lookback.clone(),
        });
    }
    lookback
}

fn breakpoints(secret: &str, root: &mut Value, mut prefix: Sha256, telemetry: &mut ClaudeCacheTelemetry) -> Option<()> {
    // Match cloak::valid_cache_control on this serde observation copy. Invalid
    // markers do not count toward preparation's four-marker limit; interpreting
    // them as breakpoints would copy a growing parallel-tool run quadratically.
    let valid_control = |cc: &Value| cc.is_object() && cc["type"] == "ephemeral";
    let automatic = root.get("cache_control").filter(|cc| valid_control(cc)).cloned();
    telemetry.automatic_cache_ttl = automatic.as_ref().map(|c| c["ttl"].as_str().unwrap_or("5m").into());
    let mut automatic_candidate = None;
    let mut prefix_bytes = 0;
    let mut recent: VecDeque<Vec<CacheFingerprint>> = VecDeque::new();
    let mut previous_group = None;
    for section in ["tools", "system", "messages"] {
        let mut section_hash = Sha256::new();
        let mut section_bytes = 0;
        let blocks = section_blocks(root, section);
        // Select once, before hashing, so a large tool run never copies an
        // ever-growing lookback at every block. Only the final eligible target
        // in a section can supply automatic caching's observation.
        let automatic_index = automatic
            .as_ref()
            .and_then(|_| blocks.iter().rposition(|(_, _, block)| automatic_target(block)));
        for (index, (path, role, block)) in blocks.into_iter().enumerate() {
            let control = block
                .as_object_mut()
                .and_then(|o| o.remove("cache_control"))
                .filter(valid_control);
            telemetry.media_present |= contains_media(block);
            let bytes = serde_json::to_vec(&(&path, &role, &*block)).ok()?;
            // Length framing prevents concatenation ambiguities. Only cache_control is excluded.
            for hasher in [&mut prefix, &mut section_hash] {
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            }
            prefix_bytes += bytes.len();
            section_bytes += bytes.len();
            let current = snapshot(secret, &prefix, prefix_bytes);
            remember(&mut recent, &mut previous_group, &path, block, &current)?;
            let target = automatic_index == Some(index);
            let lookback = record_explicit(telemetry, &path, control.as_ref(), &current, &recent, target);
            if control.is_some() && section == "messages" {
                telemetry.history_prefix = snapshot(secret, &section_hash, section_bytes);
            }
            if let Some(automatic) = &automatic
                && target
            {
                // At the last eligible block an explicit marker makes automatic
                // caching a no-op (or a provider error if TTLs conflict). Retain
                // the top-level TTL separately, never invent a duplicate write.
                automatic_candidate = control.is_none().then(|| {
                    (
                        CacheBreakpoint {
                            path: format!("cache_control:{path}"),
                            ttl: automatic["ttl"].as_str().unwrap_or("5m").into(),
                            prefix: current,
                            lookback,
                        },
                        if section == "messages" {
                            snapshot(secret, &section_hash, section_bytes)
                        } else {
                            CacheFingerprint::default()
                        },
                    )
                });
            }
        }
        match section {
            "tools" => telemetry.tools = snapshot(secret, &section_hash, section_bytes),
            "system" => telemetry.system = snapshot(secret, &section_hash, section_bytes),
            _ => {}
        }
    }
    if let Some((point, history)) = automatic_candidate {
        telemetry.breakpoints.push(point);
        telemetry.history_prefix = history;
    }
    Some(())
}

#[test]
fn automatic_cache_stops_at_the_last_eligible_block_without_duplicating_a_marker() {
    for explicit in [false, true] {
        let mut body = serde_json::json!({
            "cache_control": {"type": "ephemeral", "ttl": "1h"},
            "system": "instruction",
            "messages": [{"role": "assistant", "content": [
                {"type": "text", "text": "answer"}, {"type": "thinking"}
            ]}]
        });
        if explicit {
            body["messages"][0]["content"][0]["cache_control"] = serde_json::json!({"type": "ephemeral"});
        }
        let mut telemetry = ClaudeCacheTelemetry::default();
        breakpoints("test", &mut body, Sha256::new(), &mut telemetry).unwrap();
        assert_eq!(telemetry.automatic_cache_ttl.as_deref(), Some("1h"));
        assert_eq!(telemetry.breakpoints.len(), 1);
        let point = &telemetry.breakpoints[0];
        assert_eq!(point.ttl, if explicit { "5m" } else { "1h" });
        assert_eq!(
            point.path,
            if explicit {
                "messages.0.content.0"
            } else {
                "cache_control:messages.0.content.0"
            }
        );
        assert_eq!(point.lookback.len(), 1);
        assert!(telemetry.history_prefix.bytes > 0);
    }
}
