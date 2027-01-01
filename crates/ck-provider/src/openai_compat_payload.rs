//! Pure request and response rewrites of the OpenAI-compatible executor, each a port of
//! the Go helper named in its doc comment.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::credential::{Credential, Source};
use crate::gostr::{GoStr, trim_space};
use crate::json::{self as gj, Kind, Res};
use crate::thinking::parse_suffix;
use ck_config::Config;
use http::HeaderMap;

mod text_only;
pub(crate) use text_only::{excludes_images, normalize_tool_results_text_only};

/// One `api-keys.openai-compatibility[]` entry, the fields the executor reads.
#[derive(Debug, Clone, Default)]
pub(crate) struct Compat {
    pub name: String,
    pub disabled: bool,
    pub native_continuation: bool,
    pub support_prompt_cache_key: bool,
    pub models: Vec<CompatModel>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CompatModel {
    pub name: String,
    pub alias: String,
    pub use_max_completion_tokens: bool,
    pub input_modalities: Vec<String>,
}

fn yaml_str(v: Option<&serde_yaml_ng::Value>) -> String {
    match v {
        Some(serde_yaml_ng::Value::String(s)) => s.clone(),
        Some(serde_yaml_ng::Value::Number(n)) => n.to_string(),
        Some(serde_yaml_ng::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn yaml_bool(v: Option<&serde_yaml_ng::Value>) -> bool {
    v.and_then(serde_yaml_ng::Value::as_bool).unwrap_or(false)
}

/// `cfg.OpenAICompatibility` after `SanitizeOpenAICompatibility`: entries without a
/// base-url are dropped, so indexes match the synthesized `config_index` attribute.
fn compat_entries(cfg: &Config) -> Vec<Arc<Compat>> {
    let mut out = Vec::new();
    for group in cfg.api_key_groups("openai-compatibility") {
        if yaml_str(group.get("base-url")).trim().is_empty() {
            continue;
        }
        let models = group
            .get("models")
            .and_then(serde_yaml_ng::Value::as_sequence)
            .into_iter()
            .flatten()
            .map(|m| CompatModel {
                name: yaml_str(m.get("name")),
                alias: yaml_str(m.get("alias")),
                use_max_completion_tokens: yaml_bool(m.get("use-max-completion-tokens")),
                input_modalities: m
                    .get("input-modalities")
                    .and_then(serde_yaml_ng::Value::as_sequence)
                    .map(|s| s.iter().map(|v| yaml_str(Some(v))).collect())
                    .unwrap_or_default(),
            })
            .collect();
        out.push(Arc::new(Compat {
            name: yaml_str(group.get("name")).trim().to_owned(),
            disabled: yaml_bool(group.get("disabled")),
            native_continuation: group.as_mapping().is_none_or(ck_config::entry_native_continuation),
            support_prompt_cache_key: yaml_bool(group.get("support-prompt-cache-key")),
            models,
        }));
    }
    out
}

/// `resolveCompatConfig`: the config entry by `config_index` for config-sourced
/// credentials, else the first enabled entry whose name matches `compat_name`,
/// `provider_key` or the provider.
pub(crate) fn resolve_compat(credential: &Credential, cfg: &Config) -> Option<Arc<Compat>> {
    let entries = cfg.derived(compat_entries);
    let attr = |k: &str| credential.attributes.get(k).map(|v| v.trim()).unwrap_or_default();
    if matches!(credential.source, Source::Config { .. })
        && let Ok(index) = attr("config_index").parse::<usize>()
        && let Some(entry) = entries.get(index)
        && !entry.disabled
    {
        return Some(entry.clone());
    }
    let candidates = [attr("compat_name"), attr("provider_key"), credential.provider.trim()];
    entries
        .iter()
        .find(|entry| !entry.disabled && candidates.iter().any(|c| !c.is_empty() && c.go_eq_fold(&entry.name)))
        .cloned()
}

/// `normalizeOpenAICompatibilityModelName`.
fn model_name(model: &str) -> String {
    parse_suffix(model.trim()).model_name.trim().to_owned()
}

/// The configured model matching `model` by name, then by alias.
pub(crate) fn find_model<'a>(compat: &'a Compat, model: &str) -> Option<&'a CompatModel> {
    let model = model_name(model);
    if model.is_empty() {
        return None;
    }
    compat
        .models
        .iter()
        .find(|m| model.go_eq_fold(&model_name(&m.name)))
        .or_else(|| compat.models.iter().find(|m| model.go_eq_fold(&model_name(&m.alias))))
}

/// `Auth.AuthKind`, empty when unclassified.
pub(crate) fn auth_kind(credential: &Credential) -> &'static str {
    crate::registry::dynamic::auth_kind(credential).unwrap_or_default()
}

/// `ShouldUseMaxCompletionTokensForModel`.
pub(crate) fn uses_max_completion_tokens(compat: Option<&Compat>, upstream: &str, requested: &str) -> bool {
    let Some(compat) = compat else { return false };
    find_model(compat, upstream)
        .or_else(|| find_model(compat, requested))
        .is_some_and(|m| m.use_max_completion_tokens)
}

/// Names the output limit as the upstream reads it: DeepSeek's own address ignores
/// `max_completion_tokens`, so it gets `max_tokens`. Elsewhere a model configured for
/// `max_completion_tokens` gets that name, and any other keeps what the client sent.
pub(crate) fn normalize_max_tokens(mut payload: Vec<u8>, use_max_completion_tokens: bool, base_url: &str) -> Vec<u8> {
    let legacy = crate::openai_compat::deepseek_host(base_url);
    let (from, to) = if legacy {
        ("max_completion_tokens", "max_tokens")
    } else if use_max_completion_tokens {
        ("max_tokens", "max_completion_tokens")
    } else {
        return payload;
    };
    let source = gj::get(&payload, from);
    if source.exists() {
        if legacy || !gj::get(&payload, to).exists() {
            let raw = source.raw().to_vec();
            gj::set_raw(&mut payload, to, raw);
        }
        gj::delete(&mut payload, from);
    }
    payload
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// `helps.SetStringIfDifferent`.
pub(crate) fn set_str_if_different(body: &mut Vec<u8>, path: &str, value: &str) {
    let current = gj::get(body, path);
    if current.kind == Kind::String && *current.bytes() == *value.as_bytes() {
        return;
    }
    gj::set_str(body, path, value);
}

/// `helps.SetBoolIfDifferent`.
pub(crate) fn set_bool_if_different(body: &mut Vec<u8>, path: &str, value: bool) {
    let current = gj::get(body, path).kind;
    if current == if value { Kind::True } else { Kind::False } {
        return;
    }
    gj::set_bool(body, path, value);
}

/// `uuid.NewSHA1(uuid.NameSpaceOID, identity)`.
fn oid_uuid(identity: &str) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity.as_bytes()).to_string()
}

/// `headerValueCaseInsensitive`: first non-empty trimmed value.
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_owned)
}

/// `ClaudeCodePromptCache`: a stable key per Claude Code session, agent and model.
pub(crate) fn claude_code_prompt_cache(model: &str, payload: &[u8], headers: &HeaderMap) -> Option<String> {
    let model = model.trim();
    let session = header_value(headers, "x-claude-code-session-id").or_else(|| {
        let user_id = gj::get(payload, "metadata.user_id").str().into_owned();
        if let Some(pos) = user_id.rfind("_session_") {
            let id = &user_id[pos + "_session_".len()..];
            if !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase() || b == b'-')
            {
                return Some(id.to_owned());
            }
        }
        user_id
            .starts_with('{')
            .then(|| gj::get(user_id.as_bytes(), "session_id").str().trim().to_owned())
            .filter(|s| !s.is_empty())
    })?;
    if model.is_empty() {
        return None;
    }
    let agent = header_value(headers, "x-claude-code-agent-id").unwrap_or_else(|| "main".into());
    Some(oid_uuid(&format!(
        "cli-proxy-api:codex:claude-code\0{model}\0claude:{session}:agent:{agent}"
    )))
}

/// `EnsureResponsesUsageDetails`.
pub fn ensure_responses_usage_details(payload: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(payload);
    if trimmed.is_empty() {
        return payload.to_vec();
    }
    let patch = |body: &[u8]| -> Option<Vec<u8>> {
        if *gj::get(body, "object").bytes() == *b"response.compaction" {
            return None;
        }
        let updated = usage_details_at(usage_details_at(body.to_vec(), "response.usage"), "usage");
        (updated != body).then_some(updated)
    };
    if trimmed[0] == b'{' {
        return patch(trimmed).unwrap_or_else(|| payload.to_vec());
    }
    if !contains(payload, b"data:") {
        return payload.to_vec();
    }
    let mut modified = false;
    let lines: Vec<Vec<u8>> = payload
        .split(|&b| b == b'\n')
        .map(|line| {
            if !trim_space(line).starts_with(b"data:") {
                return line.to_vec();
            }
            // Go keeps the 5-byte prefix for an indented `data:` line, which then never
            // yields a `{` payload.
            let prefix = if line.starts_with(b"data: ") { 6 } else { 5 };
            let data = trim_space(&line[prefix..]);
            if data.first() != Some(&b'{') {
                return line.to_vec();
            }
            match patch(data) {
                Some(updated) => {
                    modified = true;
                    [&line[..prefix], &updated[..]].concat()
                }
                None => line.to_vec(),
            }
        })
        .collect();
    if modified { lines.join(&b'\n') } else { payload.to_vec() }
}

/// `ensureUsageDetailsAt`.
fn usage_details_at(mut body: Vec<u8>, path: &str) -> Vec<u8> {
    if !gj::get(&body, path).is_object() {
        return body;
    }
    for (field, leaf, empty) in [
        ("output_tokens_details", "reasoning_tokens", r#"{"reasoning_tokens":0}"#),
        ("input_tokens_details", "cached_tokens", r#"{"cached_tokens":0}"#),
    ] {
        let details_path = format!("{path}.{field}");
        let leaf_path = format!("{details_path}.{leaf}");
        let (missing, wrong_type, leaf_missing) = {
            let details = gj::get(&body, &details_path);
            let value = details.get(leaf);
            (
                !details.exists(),
                !details.is_object(),
                !value.exists() || value.kind == Kind::Null,
            )
        };
        // Go assigns sjson's result even on error (a nil body); these paths never fail
        // on a document whose usage node is an object.
        if missing {
            gj::set_int(&mut body, &leaf_path, 0);
        } else if wrong_type {
            gj::set_raw(&mut body, &details_path, empty);
        } else if leaf_missing {
            gj::set_int(&mut body, &leaf_path, 0);
        }
    }
    body
}

/// Removes invalid signatures and drops IDs without usable encrypted content unless
/// `store` is true. Normally moves reasoning text into an empty summary; a destination
/// that requires full reasoning can keep the original content.
pub(crate) fn sanitize_reasoning_encrypted_content(body: Vec<u8>, preserve_content: bool) -> Vec<u8> {
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let strip_ids = !gj::get(&body, "store").bool();
    let items = input.array();
    let mut rebuilt: Option<Vec<Vec<u8>>> = None;
    for (index, item) in items.iter().enumerate() {
        let keep = |rebuilt: &mut Option<Vec<Vec<u8>>>, raw: &[u8]| {
            if let Some(list) = rebuilt {
                list.push(raw.to_vec());
            }
        };
        let edit = |rebuilt: &mut Option<Vec<Vec<u8>>>, raw: Vec<u8>| {
            let list = rebuilt.get_or_insert_with(|| items[..index].iter().map(|i| i.raw().to_vec()).collect());
            list.push(raw);
        };
        if item.get("type").str().trim() != "reasoning" {
            keep(&mut rebuilt, item.raw());
            continue;
        }
        match sanitize_reasoning_item(item, strip_ids, preserve_content) {
            Some(next) => edit(&mut rebuilt, next),
            None => keep(&mut rebuilt, item.raw()),
        }
    }
    match rebuilt {
        Some(list) => {
            let mut body = body;
            gj::set_raw(&mut body, "input", gj::join(&list));
            body
        }
        None => body,
    }
}

/// The rewritten reasoning item, or `None` when it stays as sent.
fn sanitize_reasoning_item(item: &Res<'_>, strip_ids: bool, preserve_content: bool) -> Option<Vec<u8>> {
    let mut next = item.raw().to_vec();
    let mut changed = !preserve_content && promote_reasoning_content(item, &mut next);
    let encrypted = item.get("encrypted_content");
    if !encrypted.exists() {
        if strip_ids && item.get("id").exists() && gj::delete(&mut next, "id") {
            changed = true;
        }
        return changed.then_some(next);
    }
    let invalid = match encrypted.kind {
        Kind::String => {
            let raw = encrypted.str();
            raw != raw.trim() || crate::signature::inspect_gpt_reasoning_signature(raw.as_bytes()).is_err()
        }
        _ => true,
    };
    if !invalid || !gj::delete(&mut next, "encrypted_content") {
        return changed.then_some(next);
    }
    if strip_ids && item.get("id").exists() {
        gj::delete(&mut next, "id");
    }
    Some(next)
}

/// Moves reasoning `content` into an empty summary and clears it; true when cleared.
fn promote_reasoning_content(item: &Res<'_>, next: &mut Vec<u8>) -> bool {
    let content = item.get("content");
    if !content.is_array() || content.array().is_empty() {
        return false;
    }
    let summary = item.get("summary");
    let summary_empty =
        !summary.exists() || summary.kind == Kind::Null || (summary.is_array() && summary.array().is_empty());
    if summary_empty {
        let parts: Vec<Vec<u8>> = content
            .array()
            .iter()
            .filter(|p| p.get("type").str().trim() == "reasoning_text")
            .map(|p| p.get("text").bytes().into_owned())
            .filter(|text| !text.is_empty())
            .map(|text| {
                let mut part = br#"{"type":"summary_text"}"#.to_vec();
                gj::set_str(&mut part, "text", text);
                part
            })
            .collect();
        if !parts.is_empty() {
            gj::set_raw(next, "summary", gj::join(&parts));
        }
    }
    gj::set_raw(next, "content", "[]")
}

/// Only 429s carry a hint. Explicit tokens-per-minute limits need at least a minute.
pub(crate) fn retry_after(status: u16, headers: &HeaderMap, body: &[u8], now: SystemTime) -> Option<Duration> {
    if status != 429 {
        return None;
    }
    let header = crate::upstream::http_retry_after(headers, now).map(|at| at.duration_since(now).unwrap_or_default());
    let code = gj::get(body, "error.code").str().trim().go_lower();
    let message = gj::get(body, "error.message").str().trim().go_lower();
    let tpm = (code.contains("tpmratelimitexceeded")
        || (message.contains("tokens per minute") && message.contains("limit") && message.contains("exceeded")))
    .then_some(Duration::from_secs(60));
    header.max(tpm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_settings_are_shared_per_snapshot() {
        let text = "api-keys:\n  openai-compatibility:\n    - {name: omitted, keys: []}\n    - name: first\n      base-url: https://first.invalid\n      keys: [{api-key: fake}]\n      models: [{name: upstream, alias: client}]\n    - {name: second, base-url: 'https://second.invalid', disabled: true, keys: []}\n";
        let cfg = Config::parse(text).unwrap();
        let mut credential = Credential::relay_session("test");
        credential.source = Source::Config {
            section: "openai-compatibility".into(),
            index: 0,
        };
        credential.attributes.insert("config_index".into(), "0".into());
        let indexed = resolve_compat(&credential, &cfg).unwrap();
        assert_eq!(indexed.name, "first");
        assert_eq!(find_model(&indexed, "client").unwrap().name, "upstream");
        credential.attributes.insert("config_index".into(), "1".into());
        credential.attributes.insert("compat_name".into(), "FIRST".into());
        let by_name = resolve_compat(&credential, &cfg).unwrap();
        assert!(Arc::ptr_eq(&indexed, &by_name));
        let other = Config::parse(&text.replace("alias: client", "alias: updated")).unwrap();
        assert_eq!(resolve_compat(&credential, &other).unwrap().models[0].alias, "updated");
        assert_eq!(indexed.models[0].alias, "client");
    }

    #[test]
    fn retry_after_keeps_the_longer_delay() {
        let now = httpdate::parse_http_date("Fri, 02 Oct 2026 12:00:00 GMT").unwrap();
        let mut h = HeaderMap::new();
        assert_eq!(retry_after(503, &h, b"", now), None);
        h.insert("retry-after", "Fri, 02 Oct 2026 12:00:30 GMT".parse().unwrap());
        assert_eq!(retry_after(429, &h, b"", now), Some(Duration::from_secs(30)));
        let tpm = br#"{"error":{"code":"TPMRateLimitExceeded"}}"#;
        assert_eq!(retry_after(429, &h, tpm, now), Some(Duration::from_secs(60)));
        h.insert("retry-after", "90".parse().unwrap());
        assert_eq!(retry_after(429, &h, tpm, now), Some(Duration::from_secs(90)));
        h.insert("retry-after", "-1".parse().unwrap());
        assert_eq!(retry_after(429, &h, br#"{"error":{"code":"x"}}"#, now), None);
        assert_eq!(
            retry_after(
                429,
                &HeaderMap::new(),
                br#"{"error":{"message":"tokens per minute limit exceeded"}}"#,
                now
            ),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn reasoning_items_lose_content_and_unusable_ids() {
        let body = br#"{"input":[{"type":"message","id":"m"},{"type":"reasoning","id":"rs_1","summary":[],"content":[{"type":"reasoning_text","text":"a"}]},{"type":"reasoning","id":"rs_2","encrypted_content":"bad"},{"type":"reasoning","summary":[]}]}"#;
        let out = sanitize_reasoning_encrypted_content(body.to_vec(), false);
        assert_eq!(
            String::from_utf8_lossy(&out),
            r#"{"input":[{"type":"message","id":"m"},{"type":"reasoning","summary":[{"type":"summary_text","text":"a"}],"content":[]},{"type":"reasoning"},{"type":"reasoning","summary":[]}]}"#
        );
        let stored = br#"{"store":true,"input":[{"type":"reasoning","id":"rs_1","encrypted_content":7}]}"#;
        let out = sanitize_reasoning_encrypted_content(stored.to_vec(), false);
        assert_eq!(
            String::from_utf8_lossy(&out),
            r#"{"store":true,"input":[{"type":"reasoning","id":"rs_1"}]}"#
        );
    }

    #[test]
    fn max_tokens_rewrites_raw_values() {
        let relay = "https://relay.example/v1";
        assert_eq!(
            normalize_max_tokens(br#"{"max_tokens":1.50,"x":1}"#.to_vec(), true, relay),
            br#"{"x":1,"max_completion_tokens":1.50}"#
        );
        assert_eq!(normalize_max_tokens(br#"{"x":1}"#.to_vec(), true, relay), br#"{"x":1}"#);
        let both = br#"{"max_tokens":2,"max_completion_tokens":3}"#;
        assert_eq!(
            normalize_max_tokens(both.to_vec(), true, relay),
            br#"{"max_completion_tokens":3}"#
        );
        for kept in [
            both.as_slice(),
            br#"{"max_completion_tokens":3}"#,
            br#"{"max_tokens":2}"#,
            br#"{}"#,
        ] {
            assert_eq!(normalize_max_tokens(kept.to_vec(), false, relay), kept);
        }
    }

    #[test]
    fn deepseek_host_normalizes_max_tokens() {
        let deepseek = "https://api.deepseek.com/v1";
        for (input, expected) in [
            (r#"{ "max_tokens": 60 }"#, r#"{ "max_tokens": 60 }"#),
            (r#"{"max_completion_tokens":60}"#, r#"{"max_tokens":60}"#),
            (
                r#"{"max_tokens":30,"max_completion_tokens":60}"#,
                r#"{"max_tokens":60}"#,
            ),
            (r#"{ "model": "m" }"#, r#"{ "model": "m" }"#),
        ] {
            for configured in [false, true] {
                assert_eq!(
                    normalize_max_tokens(input.as_bytes().to_vec(), configured, deepseek),
                    expected.as_bytes(),
                    "{input} with use-max-completion-tokens={configured}"
                );
            }
        }
    }

    #[test]
    fn claude_code_session_from_payload_user_id() {
        let headers = HeaderMap::new();
        let payload = br#"{"metadata":{"user_id":"user_abc_account__session_0f-9a"}}"#;
        let a = claude_code_prompt_cache("m", payload, &headers).unwrap();
        let mut h = HeaderMap::new();
        h.insert("x-claude-code-session-id", "0f-9a".parse().unwrap());
        assert_eq!(claude_code_prompt_cache("m", b"{}", &h).unwrap(), a);
        assert!(claude_code_prompt_cache("m", br#"{"metadata":{"user_id":"x_session_ABC"}}"#, &headers).is_none());
        assert_eq!(
            claude_code_prompt_cache(
                "m",
                br#"{"metadata":{"user_id":"{\"session_id\":\"0f-9a\"}"}}"#,
                &headers
            )
            .unwrap(),
            a
        );
    }
}
