//! Replays `tests/fixtures/go_helpers.json` against the Rust ports of Go's translator
//! helpers. Each record is a call one of Go's own tests made to a helper, with the
//! arguments and results Go saw (recorded by `tests/reference/harvest` in value mode; see
//! tests/reference/README.md). Arguments arrive tagged: `s` string, `sb`/`b` base64 bytes
//! (`b` also carries Go's nil), `json` a gjson.Result (`jb` its raw bytes), `bool`, `err`
//! an error, `null` a nil interface.

use std::collections::HashMap;

use crate::json as gj;
use base64::Engine;
use serde_json::Value;

const ERR: &[u8] = b"<error>";

fn bytes(v: &Value) -> Vec<u8> {
    let b64 = |s: &Value| {
        base64::engine::general_purpose::STANDARD
            .decode(s.as_str().unwrap())
            .unwrap()
    };
    if let Some(s) = v.get("s") {
        s.as_str().unwrap().as_bytes().to_vec()
    } else if let Some(s) = v.get("sb").or_else(|| v.get("b")).or_else(|| v.get("jb")) {
        b64(s)
    } else {
        panic!("not a byte value: {v}")
    }
}

fn names(v: &Value) -> HashMap<Vec<u8>, Vec<u8>> {
    let map = v["map"].as_object().map(|m| m.iter()).into_iter().flatten();
    map.map(|(k, v)| (k.as_bytes().to_vec(), v.as_str().unwrap().as_bytes().to_vec()))
        .collect()
}

fn list(v: &Value) -> Vec<Vec<u8>> {
    v["list"].as_array().unwrap().iter().map(bytes).collect()
}

/// A list of byte strings, length-prefixed so item boundaries count. Go's nil and empty
/// lists compare equal.
fn list_out(items: &[Vec<u8>]) -> Vec<u8> {
    items
        .iter()
        .flat_map(|i| [format!("{}:", i.len()).into_bytes(), i.clone(), b"\n".to_vec()])
        .collect::<Vec<_>>()
        .concat()
}

/// Runs an in-place Rust transform on a copy of `raw`.
fn edit(raw: Vec<u8>, f: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut raw = raw;
    f(&mut raw);
    raw
}

fn flag(v: &Value) -> Vec<u8> {
    bool_out(v["bool"].as_bool().unwrap())
}

fn bool_out(b: bool) -> Vec<u8> {
    if b { b"true".to_vec() } else { b"false".to_vec() }
}

fn failed(v: &Value) -> bool {
    v.get("err").is_some()
}

/// (got, want) for one recorded call; `None` for a function without a replay arm.
fn replay(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    replay_apply_patch(fun, a, r)
        .or_else(|| replay_common(fun, a, r))
        .or_else(|| replay_tool_names(fun, a, r))
        .or_else(|| replay_gemini_turns(fun, a, r))
        .or_else(|| replay_antigravity(fun, a, r))
        .or_else(|| replay_tool_schemas(fun, a, r))
}

/// `apply_patch`.
fn replay_apply_patch(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    let arg = |i: usize| bytes(&a[i]);
    let want = || bytes(&r[0]);
    Some(match fun {
        "IsCustomTool" => (
            bool_out(crate::xlate::apply_patch::is_custom_tool(&gj::parse(&arg(0)))),
            flag(&r[0]),
        ),
        "Description" => (crate::xlate::apply_patch::description(&gj::parse(&arg(0))), want()),
        "WrapInput" => (crate::xlate::apply_patch::wrap_input(&arg(0)), want()),
        "UnwrapInput" => (
            crate::xlate::apply_patch::unwrap_input(&arg(0)).map_or(ERR.to_vec(), String::into_bytes),
            if failed(&r[1]) { ERR.to_vec() } else { want() },
        ),
        "EscapeInputFragment" => (crate::xlate::apply_patch::escape_input_fragment(&arg(0)), want()),
        "Parameters" => (crate::xlate::apply_patch::PARAMETERS.as_bytes().to_vec(), want()),
        _ => return None,
    })
}

/// `common` and the Claude tool arguments.
fn replay_common(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    let arg = |i: usize| bytes(&a[i]);
    let want = || bytes(&r[0]);
    Some(match fun {
        "DeriveClaudeUserID" => (crate::xlate::common::derive_claude_user_id(&arg(0)), want()),
        "AttachCacheControl" => (
            crate::xlate::common::attach_cache_control(arg(0), &gj::parse(&arg(1))),
            want(),
        ),
        "AttachMessageCacheControl" => (
            crate::xlate::common::attach_message_cache_control(arg(0), &gj::parse(&arg(1))),
            want(),
        ),
        "AttachToolMessageCacheControl" => (
            crate::xlate::common::attach_tool_message_cache_control(arg(0), &gj::parse(&arg(1))),
            want(),
        ),
        "SystemReminderText" => (crate::xlate::common::system_reminder_text(&arg(0)), want()),
        "RequestModelName" => (crate::xlate::common::request_model_name(&arg(0), &arg(1)), want()),
        "BuildClaudeStructuredOutputInstruction" => (
            crate::xlate::common::claude_structured_output_instruction(&gj::parse(&arg(0))),
            want(),
        ),
        "NormalizeOpenAIFileData" => {
            let pair = |mime: Vec<u8>, data: Vec<u8>| [mime, b"\n".to_vec(), data].concat();
            let got = crate::xlate::common::normalize_openai_file_data(&arg(0), &arg(1), &arg(2))
                .map_or(ERR.to_vec(), |(mime, data)| pair(mime, data));
            let ok = r[2]["bool"].as_bool().unwrap();
            (
                got,
                if ok {
                    pair(bytes(&r[0]), bytes(&r[1]))
                } else {
                    ERR.to_vec()
                },
            )
        }
        "NormalizeClaudeToolInputSchema" => {
            let schema = arg(0);
            let nil = a[0]["nil"].as_bool().unwrap_or(false);
            (
                crate::xlate::common::normalize_claude_tool_input_schema((!nil).then_some(&schema[..])),
                want(),
            )
        }
        "HasUnsupportedUnicodePropertyEscape" => (
            bool_out(crate::xlate::common::has_unsupported_unicode_property_escape(&arg(0))),
            flag(&r[0]),
        ),
        "CleanClaudeToolArgumentsWithTranslated" => (
            crate::xlate::claude_tool_args::clean_claude_tool_arguments_with_translated(
                &arg(0),
                &arg(1),
                &arg(2),
                &arg(3),
            ),
            want(),
        ),
        "IsClaudeCodeAttributionSystemText" => (
            bool_out(crate::xlate::common::is_claude_code_attribution_text(&arg(0))),
            flag(&r[0]),
        ),
        "AlignOpenAIToolCallMessages" => (
            list_out(&crate::xlate::common::align_openai_tool_call_messages_with(
                list(&a[0]),
                &list(&a[1]),
            )),
            list_out(&list(&r[0])),
        ),
        _ => return None,
    })
}

/// Interactions tool names and descriptions.
fn replay_tool_names(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    let arg = |i: usize| bytes(&a[i]);
    let want = || bytes(&r[0]);
    Some(match fun {
        "AntigravityToolNameToUpstream" => (
            crate::xlate::openai_interactions::antigravity_name_to_upstream(&arg(0)),
            want(),
        ),
        "AntigravityUpstreamToolNameToClient" => (
            crate::xlate::openai_interactions::antigravity_name_to_client(&arg(0)),
            want(),
        ),
        "ObfuscateExecCommandDescription" => (
            crate::xlate::responses_interactions::obfuscate_exec_command_description(&arg(0)),
            want(),
        ),
        "ObfuscateWriteStdinDescription" => (
            crate::xlate::responses_interactions::obfuscate_write_stdin_description(&arg(0)),
            want(),
        ),
        "IsDevinCodexAppAutomationUpdate" => (
            bool_out(crate::xlate::responses_interactions::is_devin_automation_update(
                &arg(0),
                &arg(1),
            )),
            flag(&r[0]),
        ),
        "SanitizeDevinToolDescription" => (
            crate::xlate::responses_interactions::sanitize_devin_description(&arg(0), arg(1)),
            want(),
        ),
        _ => return None,
    })
}

/// Gemini turns, parts and tool use ids.
fn replay_gemini_turns(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    let arg = |i: usize| bytes(&a[i]);
    let want = || bytes(&r[0]);
    Some(match fun {
        "ContainsJSONRef" => (
            bool_out(crate::xlate::gemini_gemini::contains_json_ref(&gj::parse(&arg(0)))),
            flag(&r[0]),
        ),
        "GeminiClaudeToolUseID" => (
            crate::xlate::antigravity_claude_response::gemini_claude_tool_use_id(&arg(0), &arg(1), &arg(2)),
            want(),
        ),
        "MergeAdjacentGeminiContents" => (
            list_out(&crate::xlate::gemini_gemini::merge_adjacent_contents(list(&a[0]))),
            list_out(&list(&r[0])),
        ),
        "ContentHasGeminiFunctionResponse" => (
            bool_out(crate::xlate::gemini_gemini::has_function_response(&arg(0))),
            flag(&r[0]),
        ),
        "ReorderGeminiUserParts" => (
            list_out(&crate::xlate::gemini_gemini::reorder_user_parts(list(&a[0]))),
            list_out(&list(&r[0])),
        ),
        "MergeAdjacentGeminiUserContents" => (
            list_out(&crate::xlate::gemini_responses::merge_adjacent_user_contents(list(
                &a[0],
            ))),
            list_out(&list(&r[0])),
        ),
        "SplitGeminiFunctionResponseTurns" => (
            list_out(&crate::xlate::antigravity_claude::split_function_response_turns(list(
                &a[0],
            ))),
            list_out(&list(&r[0])),
        ),
        "SetGeminiFunctionResponseResult" => {
            let path = String::from_utf8(arg(1)).unwrap();
            let value = arg(2);
            (
                edit(arg(0), |part| {
                    crate::xlate::gemini_gemini::set_function_response_result(part, &path, &gj::parse(&value))
                }),
                want(),
            )
        }
        _ => return None,
    })
}

/// The Antigravity request and response rewrites.
fn replay_antigravity(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    let arg = |i: usize| bytes(&a[i]);
    let want = || bytes(&r[0]);
    Some(match fun {
        "fixCLIToolResponse" => (
            crate::xlate::antigravity_gemini::fix_cli_tool_response(&arg(0), false).unwrap_or_else(|| ERR.to_vec()),
            if failed(&r[1]) { ERR.to_vec() } else { want() },
        ),
        "removeEmptyGeminiFunctionTools" => (
            edit(arg(0), crate::xlate::antigravity_gemini::remove_empty_function_tools),
            want(),
        ),
        "rewriteGeminiFunctionNames" => {
            // The arguments of the Rust call site in antigravity_gemini::convert.
            let got = edit(arg(0), |raw| {
                crate::xlate::antigravity_gemini::rewrite_function_names(
                    raw,
                    &names(&a[1]),
                    "request.contents",
                    &crate::xlate::antigravity_gemini::NAME_FIELDS,
                    &[
                        "request.toolConfig.functionCallingConfig.allowedFunctionNames",
                        "request.tool_config.function_calling_config.allowed_function_names",
                    ],
                )
            });
            (got, want())
        }
        "rewriteInteractionsFunctionNames" => {
            // Rust rewrites before wrapping the request (`contents`); Go after (`request.contents`).
            let got = edit(arg(0), |raw| {
                crate::xlate::antigravity_gemini::rewrite_function_names(
                    raw,
                    &names(&a[1]),
                    "request.contents",
                    &crate::xlate::antigravity_interactions::NAME_FIELDS,
                    &["request.toolConfig.functionCallingConfig.allowedFunctionNames"],
                )
            });
            (got, want())
        }
        "normalizeAntigravityOpenAIThinkingConfig" => (
            edit(arg(0), crate::xlate::antigravity_chat::normalize_thinking_config),
            want(),
        ),
        "restoreUsageMetadata" => (crate::xlate::antigravity_gemini::restore_usage(arg(0)), want()),
        _ => return None,
    })
}

/// Tool schemas of the Claude and Codex pairs.
fn replay_tool_schemas(fun: &str, a: &[Value], r: &[Value]) -> Option<(Vec<u8>, Vec<u8>)> {
    let arg = |i: usize| bytes(&a[i]);
    let want = || bytes(&r[0]);
    Some(match fun {
        "normalizeClaudeToolSchema" => (
            crate::xlate::claude_gemini::normalize_schema(&gj::parse(&arg(0))),
            want(),
        ),
        "lowercaseClaudeToolSchemaTypes" => (crate::xlate::claude_gemini::lowercase_types(arg(0)), want()),
        "cleanGeminiCodexToolParameters" => (
            crate::xlate::codex_gemini::clean_parameters(&gj::parse(&arg(0))),
            want(),
        ),
        "cleanedCodexToolParameters" => (
            crate::xlate::codex_interactions::cleaned_parameters(&gj::parse(&arg(0))),
            want(),
        ),
        "setInteractionsCodexRawIfDifferent" => {
            let path = String::from_utf8(arg(1)).unwrap();
            let value = arg(2);
            (
                edit(arg(0), |raw| {
                    crate::xlate::codex_interactions::set_raw_if_different(raw, &path, &gj::parse(&value))
                }),
                want(),
            )
        }
        "normalizeToolParameters" => (crate::xlate::codex_claude::normalize_tool_parameters(&arg(0)), want()),
        _ => return None,
    })
}

#[test]
fn go_helper_calls_match() {
    let doc: Value = serde_json::from_str(include_str!("../tests/fixtures/go_helpers.json")).unwrap();
    let calls = doc["calls"].as_array().unwrap();
    assert!(calls.len() > 200, "fixture holds {} calls", calls.len());
    let mut failures = Vec::new();
    for call in calls {
        let name = call["name"].as_str().unwrap();
        let fun = call["fn"].as_str().unwrap().rsplit('.').next().unwrap();
        let (args, results) = (call["args"].as_array().unwrap(), call["results"].as_array().unwrap());
        match replay(fun, args, results) {
            Some((got, want)) if got != want => failures.push(format!(
                "{name} {fun}:\n   got {}\n  want {}",
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&want)
            )),
            Some(_) => {}
            None => failures.push(format!("{name}: no replay arm for {fun}")),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} calls differ:\n{}",
        failures.len(),
        calls.len(),
        failures.join("\n")
    );
}
