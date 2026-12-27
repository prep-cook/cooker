//! Replays recorded signatures against the validation and sanitizing paths in use.

use serde_json::{Value, json};

use super::{claude::cais::inspect_claude_cais_signature, *};

impl Provider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "",
            Self::Unknown => "unknown",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::GeminiBypass => "gemini_bypass",
            Self::Gpt => "gpt",
            Self::Kimi => "kimi",
            Self::Grok => "grok",
            Self::Swe => "swe",
        }
    }
}

impl KimiSignatureMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::NonStreaming => "non_streaming",
            Self::Streaming => "streaming",
        }
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("expected string: {v}"))
}

fn b(v: &Value) -> Vec<u8> {
    crate::recorded_bytes(v)
}

fn enc(bytes: &[u8]) -> Value {
    crate::recorded_value(bytes)
}

fn provider(v: &str) -> Provider {
    match v {
        "" => Provider::Empty,
        "unknown" => Provider::Unknown,
        "claude" => Provider::Claude,
        "gemini" => Provider::Gemini,
        "gemini_bypass" => Provider::GeminiBypass,
        "gpt" => Provider::Gpt,
        "kimi" => Provider::Kimi,
        "grok" => Provider::Grok,
        "swe" => Provider::Swe,
        p => panic!("{p}"),
    }
}

fn block_kind(v: &str) -> BlockKind {
    match v {
        "" | "unknown" => BlockKind::Unknown,
        "claude_thinking" => BlockKind::ClaudeThinking,
        "gemini_model_part" => BlockKind::GeminiModelPart,
        "gemini_function_call" => BlockKind::GeminiFunctionCall,
        k => panic!("{k}"),
    }
}

fn claude_opt(v: &Value) -> ClaudeValidation {
    ClaudeValidation {
        prefix_only: v["prefix_only"].as_bool().unwrap(),
        strict: v["strict"].as_bool().unwrap(),
    }
}

fn decision_json(decision: Decision) -> Value {
    let (action, normalized, replacement) = match decision {
        Decision::Preserve(signature) => ("preserve", signature, ""),
        Decision::DropBlock => ("drop_block", String::new(), ""),
        Decision::DropSignature => ("drop_signature", String::new(), ""),
        Decision::ReplaceWithGeminiBypass => (
            "replace_with_gemini_bypass",
            String::new(),
            GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR,
        ),
        Decision::NoCompatibleReplacement => ("no_compatible_replacement", String::new(), ""),
    };
    json!({"action": action, "normalized": normalized, "replacement": replacement})
}

fn err<T>(r: &Result<T, Error>) -> Value {
    match r {
        Ok(_) => Value::Null,
        Err(e) => Value::String(e.0.clone()),
    }
}

fn replay(fn_name: &str, input: &Value) -> Option<Value> {
    Some(match fn_name {
        "detect" => json!(detect_provider(b(&input["raw"])).as_str()),
        "decide" if input["block_kind"] != "gpt_reasoning" => decision_json(decide_compatibility(
            provider(s(&input["target"])),
            &b(&input["raw"]),
            block_kind(s(&input["block_kind"])),
        )),
        "antigravity_claude" => {
            let r = compatible_antigravity_claude_thinking_signature(b(input));
            json!({"sig": r.clone().unwrap_or_default(), "ok": r.is_some()})
        }
        "split_prefix" => {
            let raw = b(input);
            match split_provider_prefix(&raw) {
                Some((p, rest)) => json!({"provider": p.as_str(), "rest": enc(rest), "ok": true}),
                None => json!({"provider": "unknown", "rest": enc(&raw), "ok": false}),
            }
        }
        "provider_from_model" => json!(provider_from_model_name(s(input)).as_str()),
        "inspect_cais" => {
            let r = inspect_claude_cais_signature(b(input));
            let info = r.as_ref().ok().map(|i| {
                json!({"first_byte": i.first_byte, "envelope_version": i.envelope_version, "channel_id": i.channel_id,
                    "model_text": i.model_text, "block_kind": i.block_kind, "context_id": i.context_id,
                    "signature_len": i.signature_len})
            });
            json!({"info": info, "err": err(&r)})
        }
        "inspect_antigravity_caqs" => {
            let r = inspect_antigravity_claude_caqs_signature(b(input));
            let info = r.as_ref().ok().map(|i| {
                json!({"first_byte": i.first_byte, "envelope_version": i.envelope_version, "channel_id": i.channel_id,
                    "model_text": i.model_text, "block_kind": i.block_kind, "context_id": i.context_id,
                    "signature_len": i.signature_len, "infrastructure": i.infrastructure,
                    "signature_in_container": i.signature_in_container})
            });
            json!({"info": info, "err": err(&r)})
        }
        "normalize_claude" => {
            let r = normalize_claude_thinking_signature(b(&input["raw"]), claude_opt(&input["opt"]));
            json!({"sig": r.clone().unwrap_or_default(), "err": err(&r)})
        }
        "normalize_claude_native" => {
            let r = normalize_claude_provider_native_thinking_signature(b(&input["raw"]), claude_opt(&input["opt"]));
            json!({"sig": r.clone().unwrap_or_default(), "err": err(&r)})
        }
        "inspect_claude_payload" => {
            let payload = wire::STD.decode(s(&input["payload"]).as_bytes()).unwrap();
            err(&validate_claude_signature_payload(&payload))
        }
        "valid_claude" if input["opt"]["base64_only"] == false => json!(is_valid_claude_thinking_signature(
            b(&input["raw"]),
            claude_opt(&input["opt"])
        )),
        "inspect_gemini" if input["opt"]["require_known_envelope"] == true => {
            json!(is_recognized_gemini_signature(&b(&input["raw"])))
        }
        "validate_pairing" => err(&validate_gemini_function_call_pairing(&b(input))),
        "inspect_gpt" => {
            let r = inspect_gpt_reasoning_signature(b(input));
            let info = r
                .as_ref()
                .ok()
                .map(|i| json!({"decoded_len": i.decoded_len, "ciphertext_len": i.ciphertext_len}));
            json!({"info": info, "err": err(&r)})
        }
        "inspect_grok" => {
            let r = inspect_grok_encrypted_content(b(input));
            let info = r
                .as_ref()
                .ok()
                .map(|i| json!({"raw_len": i.raw_len, "decoded_len": i.decoded_len}));
            json!({"info": info, "err": err(&r)})
        }
        "inspect_kimi" => {
            let r = inspect_kimi_thinking_signature(b(input));
            let info = r
                .as_ref()
                .ok()
                .map(|i| json!({"raw_len": i.raw_len, "decoded_len": i.decoded_len, "mode": i.mode.as_str()}));
            json!({"info": info, "err": err(&r)})
        }
        "sanitize_gemini" => enc(&sanitize_gemini_request_thought_signatures(
            &b(&input["body"]),
            s(&input["path"]),
        )),
        "gemini_replay" if input["block_kind"] != "gpt_reasoning" => json!(gemini_replay_signature_or_bypass(
            b(&input["raw"]),
            block_kind(s(&input["block_kind"]))
        )),
        "sanitize_claude_messages" if input["target"] == "claude" && input["drop_tool_signatures"] == true => {
            let body = b(&input["body"]);
            let preserve = input["preserve_empty_thinking_blocks"].as_bool().unwrap();
            let out = sanitize_claude_messages_for_claude_upstream(&body, preserve);
            enc(out.as_deref().unwrap_or(&body))
        }
        "strip_claude" if input["opt"]["base64_only"] == false && input["opt"]["allow_empty"] == false => enc(
            &strip_invalid_claude_thinking_blocks(&b(&input["body"]), claude_opt(&input["opt"])),
        ),
        _ => return None,
    })
}

/// protobuf-go picks a regular or non-breaking space after "proto:" per binary
/// (internal/detrand) so callers cannot depend on it; the recording build chose U+00A0.
/// Only error strings are normalized, never bodies.
fn normalize_proto_separator(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(text) if key == "err" => *text = text.replace("proto:\u{a0}", "proto: "),
                    other => normalize_proto_separator(other),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_proto_separator),
        _ => {}
    }
}

#[test]
fn replays_live_signature_calls() {
    let ran = replay_all(crate::go_calls().map(str::to_owned));
    assert!(ran["sanitize_claude_messages"] >= 30, "{ran:?}");
}

/// Every corpus signature through the targets, block kinds and validators in use.
#[test]
fn replays_go_signature_matrix() {
    use std::io::BufRead;
    let gz = include_bytes!("../../tests/fixtures/go_signature_matrix.jsonl.gz");
    let lines = std::io::BufReader::new(flate2::read::GzDecoder::new(&gz[..])).lines();
    let ran = replay_all(lines.map(Result::unwrap));
    assert!(ran["decide"] > 9000, "{ran:?}");
}

fn replay_all(lines: impl Iterator<Item = String>) -> std::collections::BTreeMap<String, usize> {
    let mut ran = std::collections::BTreeMap::<String, usize>::new();
    let mut failures = Vec::new();
    for line in lines {
        let record: Value = serde_json::from_str(&line).unwrap();
        let fn_name = s(&record["fn"]);
        let Some(got) = replay(fn_name, &record["in"]) else {
            continue;
        };
        *ran.entry(fn_name.to_owned()).or_default() += 1;
        let out = &record["out"];
        let mut want = match fn_name {
            "decide" => {
                json!({"action": out["action"], "normalized": out["normalized"], "replacement": out["replacement"]})
            }
            "inspect_claude_payload" => out["err"].clone(),
            "inspect_gemini" => json!(out["err"].is_null()),
            "sanitize_claude_messages" => out["body"].clone(),
            _ => out.clone(),
        };
        if let Value::String(text) = &mut want
            && matches!(fn_name, "validate_pairing" | "inspect_claude_payload")
        {
            *text = text.replace("proto:\u{a0}", "proto: ");
        }
        normalize_proto_separator(&mut want);
        if got != want {
            failures.push(format!(
                "{fn_name}\n  in:   {}\n  want: {want}\n  got:  {got}",
                record["in"]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} signature records differ from Go:\n{}",
        failures.len(),
        ran.values().sum::<usize>(),
        failures.iter().take(15).cloned().collect::<Vec<_>>().join("\n")
    );
    ran
}

#[test]
fn length_caps_reject_before_decoding() {
    // The recorded Go cases for these caps exceed the fixture's 64 KiB line limit.
    let huge = format!("E{}", "A".repeat(MAX_CLAUDE_THINKING_SIGNATURE_LEN));
    assert_eq!(
        normalize_claude_thinking_signature(&huge, ClaudeValidation::default())
            .unwrap_err()
            .0,
        "signature exceeds maximum length (33554432 bytes)"
    );
    assert_eq!(
        validate_gemini_signature(huge.as_bytes()).unwrap_err().0,
        "Gemini thought signature exceeds maximum length (33554432 bytes)"
    );
    let exact = "A".repeat(MAX_CLAUDE_THINKING_SIGNATURE_LEN - 4) + "AAA=";
    assert_eq!(
        validate_gemini_signature(exact.as_bytes()).unwrap_err().0,
        "invalid Gemini thought signature: unknown envelope"
    );
}

/// The two recorded sanitizer calls over 64 KiB (translator tests at 6fecc6e), rebuilt
/// byte for byte: large inline media must pass through unchanged and without copies of
/// the body being edited.
#[test]
fn large_inline_data_passes_through_like_go() {
    let cases = [
        (
            r#"{"project":"","request":{"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":"image/png","data":""#,
            r#""}},{"text":"describe"}]}]},"model":"gemini-3-flash"}"#,
            4_194_464,
            "request.contents",
        ),
        (
            r#"{"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":"video/mp4","data":""#,
            r#""}}]}],"safetySettings":[]}"#,
            20_971_630,
            "contents",
        ),
    ];
    for (prefix, suffix, total, path) in cases {
        let body = format!("{prefix}{}{suffix}", "A".repeat(total - prefix.len() - suffix.len()));
        assert_eq!(body.len(), total);
        assert_eq!(
            sanitize_gemini_request_thought_signatures(body.as_bytes(), path),
            body.as_bytes()
        );
    }
}
