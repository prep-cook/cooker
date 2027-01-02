//! Antigravity request and response shaping: antigravity_executor_request.go (envelope,
//! schema cleaning, endpoints, IDs), the payload helpers of antigravity_executor.go
//! (signature cleanup, function-response repair, web-search checks),
//! `convertStreamToNonStream`, the 429 rules of antigravity_executor_credits.go and the
//! cache-independent part of `prepareAntigravityGeminiReasoningReplayPayload`.
//!
//! Every edit is byte-level through `crate::json`, so key order, escaping and
//! malformed input behave like Go's gjson/sjson.

use ck_config::gostr::GoStr;
use std::collections::HashMap;
use std::time::Duration;

use crate::credential::Credential;
use crate::format::Format;
use crate::gostr::trim_space;
use crate::json::{self as gj, GoValue, Kind, Res};
use crate::signature::{self as sig, GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR};
use sha2::{Digest, Sha256};

use crate::gemini_payload as payload;

mod schemas;
pub(crate) use schemas::sanitize_request_schemas;
use schemas::*;
mod history;
use history::*;
pub(crate) use history::{
    ensure_boundary_user_content, ensure_leading_user_content, is_claude_provenance_id, native_part_signature,
    repair_history, sanitize_gemini_signatures, validate_request_signatures,
};
mod grounding;
pub(crate) use grounding::{grounding_uris, is_search_redirect, resolves_grounding_urls};
mod merge;
pub(crate) use merge::merge_stream;

#[cfg(test)]
thread_local! {
    // Declaration visits, bulk splices, and path-based replacement rescans.
    static SCHEMA_WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) };
}

pub(crate) const BASE_URL_DAILY: &str = "https://daily-cloudcode-pa.googleapis.com";
pub(crate) const GENERATE_PATH: &str = "/v1internal:generateContent";
pub(crate) const STREAM_PATH: &str = "/v1internal:streamGenerateContent";
pub(crate) const COUNT_TOKENS_PATH: &str = "/v1internal:countTokens";

/// `antigravityShortQuotaCooldownThreshold`.
const SHORT_COOLDOWN_THRESHOLD: Duration = Duration::from_secs(300);
/// Shorter delays do not cool down the credential.
const MIN_SHORT_COOLDOWN: Duration = Duration::from_secs(3);

fn lower_contains(model: &str, needle: &str) -> bool {
    model.go_lower().contains(needle)
}

/// `antigravityUsesReasoningReplayCache`: Gemini-family models (not Claude).
pub(crate) fn uses_reasoning_replay(model: &str) -> bool {
    let model = model.go_lower();
    !model.contains("claude") && (model.contains("gemini") || model.contains("flash") || model.contains("agent"))
}

/// Execute sends Claude, Gemini 3 Pro and Gemini 3.1 Flash Image models through the
/// stream endpoint and merges the answer (`executeClaudeNonStream`).
pub(crate) fn merges_stream(model: &str) -> bool {
    lower_contains(model, "claude") || model.contains("gemini-3-pro") || model.contains("gemini-3.1-flash-image")
}

// ---------------------------------------------------------------------------------------
// Credential fields

fn attr<'a>(credential: &'a Credential, key: &str) -> &'a str {
    credential.attributes.get(key).map(|v| v.trim()).unwrap_or_default()
}

fn meta<'a>(credential: &'a Credential, key: &str) -> &'a str {
    credential.str(key).map(str::trim).unwrap_or_default()
}

/// `resolveCustomAntigravityBaseURL`: the `base_url` attribute, else metadata.
fn custom_base_url(credential: &Credential) -> Option<String> {
    [attr(credential, "base_url"), meta(credential, "base_url")]
        .into_iter()
        .find(|v| !v.is_empty())
        .map(|v| v.trim_end_matches('/').to_owned())
}

/// `antigravityLoadCodeAssistBaseURL`: the custom base, else the production endpoint.
pub(crate) fn load_code_assist_base_url(credential: &Credential) -> String {
    custom_base_url(credential).unwrap_or_else(|| crate::antigravity_auth::API_ENDPOINT.to_owned())
}

/// `resolveAntigravityRequestBaseURL`: the custom base, else the daily endpoint.
pub(crate) fn base_url(credential: &Credential) -> String {
    custom_base_url(credential).unwrap_or_else(|| BASE_URL_DAILY.to_owned())
}

/// `antigravityConfiguredUserAgent`: the `user_agent` attribute, else metadata.
fn configured_user_agent(credential: &Credential) -> &str {
    [attr(credential, "user_agent"), meta(credential, "user_agent")]
        .into_iter()
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// `resolveUserAgent`.
pub(crate) fn user_agent(credential: &Credential) -> String {
    crate::antigravity_version::request_user_agent(configured_user_agent(credential))
}

// ---------------------------------------------------------------------------------------
// Envelope and identifiers

/// `generateRequestID`.
fn request_id() -> String {
    format!("agent-{}", uuid::Uuid::new_v4())
}

/// `generateImageGenRequestID`.
fn image_request_id() -> String {
    format!(
        "image_gen/{}/{}/12",
        chrono::Utc::now().timestamp_millis(),
        uuid::Uuid::new_v4()
    )
}

/// `generateSessionID`: a random negative decimal below 9e18.
fn random_session_id() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    format!("-{}", u64::from_be_bytes(bytes) % 9_000_000_000_000_000_000)
}

/// The non-negative i64 of a SHA-256 prefix, as Go's session IDs encode it.
fn digest_i64(data: &[u8]) -> i64 {
    let sum = Sha256::digest(data);
    let value = u64::from_be_bytes(sum[..8].try_into().expect("digest prefix"));
    (value & 0x7FFF_FFFF_FFFF_FFFF) as i64
}

/// `generateStableSessionID`: from the first user turn's first text part, else random.
pub(crate) fn stable_session_id(payload: &[u8]) -> String {
    let contents = gj::get(payload, "request.contents");
    if !contents.is_array() {
        return random_session_id();
    }
    for content in contents.array() {
        if *content.get("role").bytes() != *b"user" {
            continue;
        }
        let text = content.get("parts.0.text").bytes();
        if text.is_empty() {
            continue;
        }
        return format!("-{}", digest_i64(&text));
    }
    random_session_id()
}

/// `helps.DerivedAntigravitySessionID` for Go's `derived_session_id` metadata.
pub(crate) fn derived_session_id(derived: Option<&str>) -> String {
    let derived = derived.map(str::trim).unwrap_or_default();
    if derived.is_empty() {
        return String::new();
    }
    let seed = [b"cli-proxy-api:antigravity:derived-session\x00", derived.as_bytes()].concat();
    format!("-{}", digest_i64(&seed))
}

/// `geminiToAntigravity`: model, user agent, request type, project and request and
/// session IDs on the envelope; `request.safetySettings` removed and a top-level
/// `toolConfig` moved into the request.
pub(crate) fn gemini_to_antigravity(model: &str, body: Vec<u8>, project: &str, derived_session: &str) -> Vec<u8> {
    let mut out = payload::set_str_if_different(body, "model", model);
    out = payload::set_str_if_different(out, "userAgent", "antigravity");
    let image = model.contains("image");
    let mut kind = String::from_utf8_lossy(trim_space(&gj::get(&out, "requestType").bytes())).into_owned();
    if kind.is_empty() {
        kind = if image { "image_gen" } else { "agent" }.to_owned();
        gj::set_str(&mut out, "requestType", &kind);
    }
    if project.is_empty() {
        gj::delete(&mut out, "project");
    } else {
        out = payload::set_str_if_different(out, "project", project);
    }
    if image {
        gj::set_str(&mut out, "requestId", image_request_id());
    } else if kind != "web_search" {
        gj::set_str(&mut out, "requestId", request_id());
        let mut session = String::from_utf8_lossy(trim_space(&gj::get(&out, "request.sessionId").bytes())).into_owned();
        if session.is_empty() {
            session = derived_session.trim().to_owned();
        }
        if session.is_empty() {
            // The edits above leave `request.contents`, its only source, as it came.
            session = stable_session_id(&out);
        }
        gj::set_str(&mut out, "request.sessionId", session);
    }
    gj::delete(&mut out, "request.safetySettings");
    let tool_config = gj::get(&out, "toolConfig");
    if tool_config.exists() && !gj::get(&out, "request.toolConfig").exists() {
        let raw = tool_config.raw().to_vec();
        gj::set_raw(&mut out, "request.toolConfig", raw);
        gj::delete(&mut out, "toolConfig");
    }
    out
}

/// The most tokens `model` answers with at Antigravity: as registered, else from its own
/// catalog channel, because the same ID elsewhere can have another limit or none.
fn completion_limit(model: &str) -> Option<i64> {
    use crate::registry::{lookup_model, pinned, registered_model};
    let own = || {
        pinned()
            .channel("antigravity")
            .iter()
            .find(|info| info.id == model)
            .cloned()
    };
    registered_model(model, Some("antigravity"))
        .or_else(own)
        .or_else(|| lookup_model(model, None))?
        .raw
        .get("max_completion_tokens")?
        .as_i64()
}

/// The `buildRequest` body edits after the envelope: the registry's completion limit
/// caps `maxOutputTokens`, schemas are cleaned, then Claude models validate function
/// calls. Go also deleted `maxOutputTokens` for every other model; Antigravity obeys it.
pub(crate) fn finish_request(model: &str, mut body: Vec<u8>) -> Vec<u8> {
    let max = gj::get(&body, "request.generationConfig.maxOutputTokens");
    if max.kind == Kind::Number
        && let Some(limit) = completion_limit(model)
        && limit > 0
        && max.int() > limit
    {
        gj::set_int(&mut body, "request.generationConfig.maxOutputTokens", limit);
    }
    let claude = model.contains("claude");
    if needs_schema_sanitization(&body) {
        let antigravity_schema = claude || model.contains("gemini-3-pro") || model.contains("gemini-3.1-pro");
        body = sanitize_request_schemas(body, antigravity_schema, claude);
    }
    if claude {
        gj::set_str(&mut body, "request.toolConfig.functionCallingConfig.mode", "VALIDATED");
    }
    body
}

/// `obfuscateSensitiveWords` (helps.ObfuscateSensitiveWordsInSystemInstruction): text
/// of `request.systemInstruction` / `request.system_instruction`, as a string or parts.
pub(crate) fn obfuscate_system_instruction(body: Vec<u8>, obfuscate: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut out = body;
    for path in ["request.systemInstruction", "request.system_instruction"] {
        let instruction = gj::get(&out, path).into_owned();
        if !instruction.exists() {
            continue;
        }
        if instruction.kind == Kind::String {
            let text = instruction.bytes();
            let changed = obfuscate(&text);
            if changed != *text {
                gj::set_str(&mut out, path, changed);
            }
            continue;
        }
        let parts = instruction.get("parts");
        if !parts.is_array() {
            continue;
        }
        for (i, part) in parts.array().iter().enumerate() {
            let text = part.get("text");
            if text.kind != Kind::String {
                continue;
            }
            let text = text.bytes();
            let changed = obfuscate(&text);
            if changed != *text {
                gj::set_str(&mut out, &format!("{path}.parts.{i}.text"), changed);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// 429 rules

/// What a 429 answer means for the credential (`antigravity429DecisionKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateLimit {
    NoLocalAction,
    ShortCooldownSwitchAuth,
    FullQuotaExhausted,
}

/// `decideAntigravity429`: what the answer's body and its retry delay call for.
pub(crate) fn decide_429(body: &[u8], retry: Option<Duration>) -> RateLimit {
    if body.is_empty() {
        return RateLimit::NoLocalAction;
    }
    let status = gj::get(body, "error.status").bytes().into_owned();
    if !trim_space(&status).eq_ignore_ascii_case(b"RESOURCE_EXHAUSTED") {
        return RateLimit::NoLocalAction;
    }
    let details = gj::get(body, "error.details");
    if details.is_array() {
        for detail in details.array() {
            if *detail.get("@type").bytes() != *b"type.googleapis.com/google.rpc.ErrorInfo" {
                continue;
            }
            let reason = trim_space(&detail.get("reason").bytes()).to_vec();
            if reason.eq_ignore_ascii_case(b"QUOTA_EXHAUSTED") {
                return RateLimit::FullQuotaExhausted;
            }
            if reason.eq_ignore_ascii_case(b"RATE_LIMIT_EXCEEDED") {
                return match retry {
                    Some(d) if d >= SHORT_COOLDOWN_THRESHOLD => RateLimit::FullQuotaExhausted,
                    Some(d) if d >= MIN_SHORT_COOLDOWN => RateLimit::ShortCooldownSwitchAuth,
                    _ => RateLimit::NoLocalAction,
                };
            }
        }
    }
    let lower = String::from_utf8_lossy(body).go_lower();
    if ["quota_exhausted", "quota exhausted"].iter().any(|k| lower.contains(k)) {
        return RateLimit::FullQuotaExhausted;
    }
    RateLimit::NoLocalAction
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every call Go's request-helper tests make (and a sample of the executor tests'
    /// calls), recorded with Go's results.
    #[test]
    fn helpers_match_go() {
        let records: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/antigravity_helpers_go.json")).unwrap();
        let mut ran = std::collections::BTreeMap::<String, usize>::new();
        for r in &records {
            let s = |k: &str| r[k].as_str().unwrap_or_default();
            let (fun, test) = (s("fn"), s("test"));
            let input = s("in").as_bytes().to_vec();
            let from = || Format::parse(s("from")).unwrap();
            let got = match fun {
                "validate" => validate_signatures_with(
                    s("model"),
                    from(),
                    &input,
                    r["cache_on"].as_bool().unwrap(),
                    r["strict"].as_bool().unwrap(),
                ),
                "sanitize_signatures" => sanitize_gemini_signatures(s("model"), input),
                "normalize_roles" => normalize_function_response_roles(input),
                "repair_names" => repair_function_response_names(input),
                "sanitize_schemas" => sanitize_request_schemas(
                    input,
                    r["flag"].as_bool().unwrap_or(false),
                    r["claude"].as_bool().unwrap_or(false),
                ),
                "resolves_grounding" => {
                    let got = resolves_grounding_urls(from(), s("original").as_bytes(), &input);
                    assert_eq!(got, r["bool"].as_bool().unwrap_or(false), "{test}: {fun}");
                    *ran.entry(fun.into()).or_default() += 1;
                    continue;
                }
                "base_url" => {
                    // Go's test auths carry the provider outside their metadata.
                    let mut metadata = r["metadata"].as_object().cloned().unwrap_or_default();
                    metadata.entry("type").or_insert("antigravity".into());
                    let dir = std::path::Path::new("/fixture");
                    let mut c = crate::credentials::from_document(dir, &dir.join("ag.json"), metadata)
                        .unwrap()
                        .unwrap();
                    for (k, v) in r["attributes"].as_object().into_iter().flatten() {
                        c.attributes.insert(k.clone(), v.as_str().unwrap().to_owned());
                    }
                    base_url(&c).into_bytes()
                }
                other => panic!("unknown helper {other}"),
            };
            assert_eq!(String::from_utf8_lossy(&got), s("out"), "{test}: {fun}({})", s("in"));
            *ran.entry(fun.into()).or_default() += 1;
        }
        assert_eq!(ran.len(), 7, "fixture lost a helper: {ran:?}");
        assert!(
            records.iter().any(|r| r["claude"] == true),
            "fixture lost the Claude-model schema cleaning"
        );
        assert!(records.len() >= 600, "fixture lost cases: {}", records.len());
    }

    /// Go `url.Parse` semantics: scheme case-insensitive, host exact, escapes decoded.
    #[test]
    fn search_redirects_follow_go_url_parse() {
        let base = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/";
        assert!(is_search_redirect(&format!("{base}AAA")));
        assert!(is_search_redirect(
            "HTTPS://vertexaisearch.cloud.google.com/grounding-api-redirect/x?y#z"
        ));
        assert!(is_search_redirect(
            "https://u@vertexaisearch.cloud.google.com/grounding-api-redirect%2Fx"
        ));
        assert!(!is_search_redirect(
            "https://VERTEXAISEARCH.cloud.google.com/grounding-api-redirect/x"
        ));
        assert!(!is_search_redirect(
            "https://vertexaisearch.cloud.google.com:443/grounding-api-redirect/x"
        ));
        assert!(!is_search_redirect(
            "http://vertexaisearch.cloud.google.com/grounding-api-redirect/x"
        ));
        assert!(!is_search_redirect(&format!("{base}%zz")));
        assert!(!is_search_redirect(&format!("{base}x#%g")));
        assert!(!is_search_redirect(&format!("{base}x\t")));
        assert!(!is_search_redirect(
            "https://vertexaisearch.cloud.google.com/grounding-api-redirect"
        ));
    }

    /// A call takes the first free response with its ID, or with its name when it has no
    /// ID, whatever ID that response has; the rest keep their order.
    #[test]
    fn responses_follow_their_calls() {
        // Calls and responses as the fields of their parts; the answer is the order the
        // responses end up in, by their positions before.
        let paired = |calls: &[&str], responses: &[&str]| -> Vec<i64> {
            let calls: Vec<String> = calls
                .iter()
                .map(|fields| format!(r#"{{"functionCall":{{{fields}}}}}"#))
                .collect();
            let responses: Vec<String> = responses
                .iter()
                .enumerate()
                .map(|(n, fields)| format!(r#"{{"functionResponse":{{{fields},"response":{{"n":{n}}}}}}}"#))
                .collect();
            let body = format!(
                r#"{{"request":{{"contents":[{{"role":"model","parts":[{}]}},{{"role":"user","parts":[{}]}}]}}}}"#,
                calls.join(","),
                responses.join(",")
            );
            let out = normalize_function_response_roles(body.into_bytes());
            gj::get(&out, "request.contents.1.parts")
                .array()
                .iter()
                .map(|part| part.get("functionResponse.response.n").int())
                .collect()
        };
        let order = paired(
            &[
                r#""name":"f""#,
                r#""id":"a","name":"f""#,
                r#""id":"a","name":"g""#,
                r#""name":"f""#,
                r#""args":{}"#,
                r#""id":"z","name":"h""#,
            ],
            &[
                r#""id":"a","name":"f""#,
                r#""name":"f""#,
                r#""id":"a","name":"g""#,
                r#""name":"x""#,
                r#""name":"h""#,
                r#""id":"b","name":"f""#,
            ],
        );
        assert_eq!(order, [0, 2, 1, 3, 4, 5]);
        // A turn with one call pairs the same way.
        let by_id = paired(&[r#""id":"b""#], &[r#""name":"x""#, r#""id":"b","name":"f""#]);
        assert_eq!(by_id, [1, 0]);
        let by_name = paired(&[r#""name":"h""#], &[r#""name":"x""#, r#""id":"c","name":"h""#]);
        assert_eq!(by_name, [1, 0]);
        let unmatched = paired(&[r#""id":"z","name":"h""#], &[r#""name":"x""#, r#""name":"h""#]);
        assert_eq!(unmatched, [0, 1]);
    }

    #[test]
    fn provenance_ids_need_32_hex_digits() {
        assert!(is_claude_provenance_id(
            b" cpa_gemini_0123456789ABCDEF0123456789abcdef "
        ));
        assert!(!is_claude_provenance_id(b"cpa_gemini_0123456789abcdef0123456789abcde"));
        assert!(!is_claude_provenance_id(b"cpa_gemini_0123456789abcdef0123456789abcdeg"));
    }

    #[test]
    fn rate_limit_thresholds() {
        let none = http::HeaderMap::new();
        let decide = |body: &[u8]| {
            let retry = crate::antigravity_auth::parse_retry_delay(&none, body, crate::quota::MAX_WINDOW);
            decide_429(body, retry)
        };
        let body = |delay: &str| {
            format!(
                r#"{{"error":{{"status":"RESOURCE_EXHAUSTED","details":[{{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"RATE_LIMIT_EXCEEDED"}},{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"{delay}"}}]}}}}"#
            )
        };
        assert_eq!(decide(body("2.9s").as_bytes()), RateLimit::NoLocalAction);
        assert_eq!(decide(body("3s").as_bytes()), RateLimit::ShortCooldownSwitchAuth);
        assert_eq!(decide(body("299s").as_bytes()), RateLimit::ShortCooldownSwitchAuth);
        assert_eq!(decide(body("300s").as_bytes()), RateLimit::FullQuotaExhausted);
        assert_eq!(
            decide(br#"{"error":{"status":"resource_exhausted","message":"Quota Exhausted now"}}"#),
            RateLimit::FullQuotaExhausted
        );
        assert_eq!(
            decide(br#"{"error":{"status":"UNAVAILABLE","message":"quota exhausted"}}"#),
            RateLimit::NoLocalAction
        );
    }

    /// Cleaning the schemas of many tool declarations is one pass over the tools: a
    /// search from the start of the tools for each declaration took minutes here. Both
    /// spellings of the declarations key appear, in both orders.
    #[test]
    fn tool_schemas_are_cleaned_in_one_pass() {
        let declaration = r#"{"name":"t","parametersJsonSchema":{"type":"object","$schema":"x","properties":{"a":{"type":["string","null"]}},"additionalProperties":false}}"#;
        let one = format!(r#"{{"request":{{"tools":[{{"functionDeclarations":[{declaration}]}}]}}}}"#);
        let one = sanitize_request_schemas(one.into_bytes(), true, false);
        let cleaned = gj::get(&one, "request.tools.0.functionDeclarations.0").raw().to_vec();
        let cleaned = String::from_utf8(cleaned).unwrap();
        assert!(cleaned.contains(r#""parameters":"#) && !cleaned.contains("parametersJsonSchema"));
        let body = |declaration: &str| {
            let list = vec![declaration; 1_000].join(",");
            format!(
                r#"{{"request":{{"tools":[{{"functionDeclarations":[{list}],"function_declarations":[{list}]}},{{"function_declarations":[{list}],"functionDeclarations":[{list}]}}]}}}}"#
            )
        };
        SCHEMA_WORK.set((0, 0, 0));
        let many = sanitize_request_schemas(body(declaration).into_bytes(), true, false);
        assert_eq!(
            SCHEMA_WORK.get(),
            (4_000, 1, 0),
            "one visit per declaration, one splice, no rescans"
        );
        assert_eq!(String::from_utf8(many).unwrap(), body(&cleaned));
    }

    /// Each of the two costly schemas takes over half of the work one request may cost.
    #[test]
    fn the_schemas_of_one_request_share_the_work() {
        let props: Vec<String> = (0..11_000).map(|i| format!(r#""p{i}":{{}}"#)).collect();
        let costly = format!(r#"{{"type":"object","properties":{{{}}}}}"#, props.join(","));
        let body = format!(
            r#"{{"request":{{"tools":[{{"functionDeclarations":[{{"name":"a","parameters":{costly}}}]}}],"generationConfig":{{"responseSchema":{costly}}}}}}}"#
        );
        let out = sanitize_request_schemas(body.into_bytes(), false, false);
        let tool = gj::get(&out, "request.tools.0.functionDeclarations.0.parameters");
        assert!(tool.raw() == costly.as_bytes());
        let response = gj::get(&out, "request.generationConfig.responseSchema");
        assert_eq!(response.raw(), br#"{"type":"object"}"#);
    }

    /// Go b8d4e14a's TestSanitizeAntigravityRequestSchemasScalesLinearlyWithDeclarations:
    /// 256 declarations, each renamed and cleaned on its own bytes, with Go's expected
    /// bytes. (The fixture skips this call: Go's recorder drops records over 32 KiB.)
    #[test]
    fn many_declarations_match_go() {
        let pad = "x".repeat(4096);
        let (mut input, mut want) = (Vec::new(), Vec::new());
        for i in 0..256 {
            input.push(format!(
                r#"{{"name":"tool_{i}","description":"{pad}","parametersJsonSchema":{{"type":"object","$id":"drop","properties":{{"q":{{"type":"string"}}}}}}}}"#
            ));
            want.push(format!(
                r#"{{"name":"tool_{i}","description":"{pad}","parameters":{{"type":"object","properties":{{"q":{{"type":"string"}},"_":{{"type":"boolean"}}}},"required":["_"]}}}}"#
            ));
        }
        let wrap = |list: &[String]| {
            format!(
                r#"{{"request":{{"tools":[{{"functionDeclarations":[{}]}}]}}}}"#,
                list.join(",")
            )
        };
        let got = sanitize_request_schemas(wrap(&input).into_bytes(), true, false);
        assert!(
            String::from_utf8(got).unwrap() == wrap(&want),
            "sanitized tools diverged from Go's bytes"
        );
    }
}
