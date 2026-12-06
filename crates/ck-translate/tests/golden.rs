// Source: prep-cook/cooker 546ca49d crates/ck-translate/tests/golden.rs
//! Replays Go-generated goldens (tests/reference) for every pair in tests/fixtures/pairs.
#[path = "golden/dynamic.rs"]
mod dynamic;
#[path = "golden/translation_cases.rs"]
mod translation_cases;

use ck_provider::format::Format;
use ck_provider::json as gj;
use ck_provider::xlate::{
    RequestCtx, ResponseCtx, go_stream, pair, sse::Framer, token_count, translate_request, translate_token_count,
};
use dynamic::{Dyn, normalize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn field(v: &Value, bytes: bool) -> Vec<u8> {
    let s = v.as_str().unwrap_or_default();
    if bytes {
        s.chars().map(|c| c as u32 as u8).collect()
    } else {
        s.as_bytes().to_vec()
    }
}

/// A request translation's output, or its refusal as `REFUSED:<message>`: Go records the
/// refusal as the fixture's `request_error`.
fn request_output(result: Result<Vec<u8>, ck_provider::xlate::Error>) -> Vec<u8> {
    result.unwrap_or_else(|e| format!("REFUSED:{}", e.0).into_bytes())
}

/// Fixtures regenerated at v8.0.35 whose port is still open: pair, fixture name (unique
/// within a pair; see `pending` for numbered repeats) and the work that closes them. Every fixture an entry matches must still fail, so the list
/// shrinks as ports land and a listed fixture cannot hide a passing neighbour's regression.
const PENDING: &[(&str, &str, &str)] = &[
    (
        "claude->codex",
        "TestConvertClaudeRequestToCodex_AssistantMetaSignatureToReasoningItem:731",
        "signature replay: Meta Muse envelopes (7a0b7563, cc5682c5, 674dbe8f, a68c7d8e)",
    ),
    (
        "claude->codex",
        "TestConvertClaudeRequestToCodex_AssistantRoutedMetaSignatureToReasoningItem:764",
        "signature replay: Meta Muse envelopes (7a0b7563, cc5682c5, 674dbe8f, a68c7d8e)",
    ),
    (
        "claude->codex",
        "TestConvertClaudeRequestToCodex_AssistantRoutedMetaSignatureToReasoningItem:781",
        "signature replay: Meta Muse envelopes (7a0b7563, cc5682c5, 674dbe8f, a68c7d8e)",
    ),
    (
        "claude->codex",
        "TestConvertClaudeRequestToCodex_AssistantRoutedMetaSignatureToReasoningItem:788",
        "signature replay: Meta Muse envelopes (7a0b7563, cc5682c5, 674dbe8f, a68c7d8e)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellDeclarationSurvivesChatTranslation:16",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellHistoryWithoutDeclaration:171#*",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellInvalidActions:37#*",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellInvalidActions:44:stream#*",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellOnlyExplicitLocalEnvironment:157#*",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellRoundTrip:37",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellRoundTrip:44:stream",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellRoundTrip:69",
        "Responses local_shell tool (91c934f6)",
    ),
    (
        "openai-response->openai",
        "TestLocalShellRoundTrip:103",
        "Responses local_shell tool (91c934f6)",
    ),
];

/// A key names one fixture; a key ending in `#*` names that fixture and its numbered repeats
/// (`name#2`, `name#3`, ...).
fn pending(pair: &str, fixture: &Value) -> Option<usize> {
    let name = fixture["name"].as_str().unwrap_or_default();
    PENDING.iter().position(|(p, key, _)| {
        *p == pair
            && match key.strip_suffix("#*") {
                Some(base) => name
                    .strip_prefix(base)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('#')),
                None => name == *key,
            }
    })
}

fn run(client: Format, upstream: Format, f: &Value, bytes: bool, tool_search: bool) -> Vec<Vec<u8>> {
    let model = f["model"].as_str().unwrap();
    let pair = pair(client, upstream).unwrap();
    let original = field(&f["original"], bytes);
    let translated = field(&f["translated"], bytes);
    let rctx = ResponseCtx {
        model,
        original_request: &original,
        translated_request: &translated,
        tool_search,
    };
    let input = field(&f["input"], bytes);
    let ctx = RequestCtx {
        model,
        stream: f["stream"].as_bool().unwrap_or(false),
        tool_search,
    };
    match f["path"].as_str().unwrap() {
        "request" => vec![request_output(translate_request(client, upstream, &ctx, &input))],
        "request_compat" => vec![request_output(match (client, upstream) {
            (Format::OpenAI, Format::Claude) => ck_provider::xlate::openai_to_claude_with_compat(&ctx, &input),
            (Format::OpenAIResponse, Format::Claude) => {
                ck_provider::xlate::responses_to_claude_with_compat(&ctx, &input)
            }
            (Format::Claude, Format::OpenAI) => ck_provider::xlate::claude_to_openai_with_compat(&ctx, &input),
            (Format::Claude, Format::Gemini) => ck_provider::xlate::claude_to_gemini_with_compat(&ctx, &input),
            (Format::Claude, Format::Codex) => ck_provider::xlate::claude_to_codex_with_compat(&ctx, &input),
            (Format::Claude, Format::Interactions) => {
                ck_provider::xlate::claude_to_interactions_with_compat(&ctx, &input)
            }
            other => panic!("no compat request for {other:?}"),
        })],
        "request_envelope" => {
            // The executor's ResolvedModelInfo with native web search on.
            let info = ck_provider::registry::ModelInfo::from_raw(
                serde_json::json!({"id": model, "native_capabilities": {"web_search": true}})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
            vec![request_output(ck_provider::xlate::translate_request_envelope(
                client,
                upstream,
                &ctx,
                &input,
                Some(&info),
            ))]
        }
        // Go returns nil (written as "") when the apply_patch bridge rejects the body.
        "non_stream" => vec![match (pair.non_stream)(&rctx, &input) {
            Ok(out) => out,
            Err(e) if e.0 == ck_provider::xlate::APPLY_PATCH_UPSTREAM_ERROR => vec![],
            Err(e) => panic!("non_stream failed: {e}"),
        }],
        "token_count" => vec![translate_token_count(
            client,
            upstream,
            f["count"].as_i64().unwrap_or(0),
            &input,
        )],
        "stream" => {
            let mut s = go_stream(client, upstream).unwrap()(&rctx);
            let mut out = vec![];
            for line in f["lines"].as_array().unwrap() {
                out.extend(s.line(&field(line, bytes)).unwrap());
            }
            out
        }
        other => panic!("unknown fixture path {other}"),
    }
}

/// JSON with object keys sorted recursively (for outputs whose Go key order varies).
fn canonical(raw: &[u8]) -> Vec<u8> {
    fn sorted(value: Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<(String, Value)> = map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                Value::Object(entries.into_iter().collect())
            }
            Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
            other => other,
        }
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(value) => serde_json::to_vec(&sorted(value)).unwrap(),
        Err(_) => raw.to_vec(),
    }
}

/// Replays one fixture; returns its mismatches.
fn check(client: Format, upstream: Format, f: &Value, bytes: bool, tool_search: bool) -> Vec<String> {
    let mut expected: Vec<Vec<u8>> = f["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|o| o.as_array().unwrap().iter().map(|c| field(c, bytes)))
        .collect();
    if let Some(refusal) = f["request_error"].as_str() {
        expected = vec![format!("REFUSED:{refusal}").into_bytes()];
    }
    let dynamics: Vec<Dyn> = f["dynamic"]
        .as_array()
        .map(|d| {
            d.iter()
                .map(|d| Dyn {
                    out: d["out"].as_u64().unwrap() as usize,
                    data: d["data"].as_i64().unwrap(),
                    path: d["path"].as_str().unwrap().into(),
                    prefix: d["prefix"].as_str().unwrap_or_default().into(),
                    time: d["time"].as_bool().unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();
    // Mismatches found while running (chunk counts, error states).
    let mut early: Vec<String> = vec![];
    let start = now();
    let mut actual = if f["path"] == "stream" {
        // Compare per input line: chunk boundaries matter.
        let model = f["model"].as_str().unwrap();
        let original = field(&f["original"], bytes);
        let translated = field(&f["translated"], bytes);
        let rctx = ResponseCtx {
            model,
            original_request: &original,
            translated_request: &translated,
            tool_search,
        };
        let mut s = go_stream(client, upstream).unwrap()(&rctx);
        let mut out = vec![];
        let lines = f["lines"].as_array().unwrap();
        for (i, line) in lines.iter().enumerate() {
            let chunks = s.line(&field(line, bytes)).unwrap();
            let want = f["outputs"][i].as_array().unwrap().len();
            if chunks.len() != want {
                early.push(format!("line {i} produced {} chunks, Go {want}", chunks.len()));
            }
            out.extend(chunks);
        }
        if f["finalize"].as_bool().unwrap_or(false) {
            let chunks = s.finalize_tool_input();
            let want = f["outputs"][lines.len()].as_array().unwrap().len();
            if chunks.len() != want {
                early.push(format!("finalize produced {} chunks, Go {want}", chunks.len()));
            }
            out.extend(chunks);
        }
        if s.tool_input_failed() != f["tool_error"].as_bool().unwrap_or(false) {
            early.push("tool input error state differs from Go".to_owned());
        }
        out
    } else {
        let out = run(client, upstream, f, bytes, tool_search);
        if f["path"] == "non_stream"
            && out[0].is_empty() != f["tool_error"].as_bool().unwrap_or(false)
            && f["tool_error"].as_bool().unwrap_or(false)
        {
            early.push("Go rejected the apply_patch body, Rust did not".to_owned());
        }
        if f["path"] == "non_stream" && f["tool_error"].as_bool().unwrap_or(false) && out[0].is_empty() {
            // Go's executors answer 502 and drop whatever body the translator
            // returned with ToolInputError set; Rust returns the error instead.
            expected.clone()
        } else {
            out
        }
    };
    if let Some(variants) = f["variants"].as_array()
        && let Some(out) = actual.first()
        && variants.iter().any(|v| canonical(&field(v, bytes)) == canonical(out))
    {
        // Go's own output order varies here (map iteration); any order it
        // produced is accepted.
        actual = expected.clone();
    }
    let end = now();
    if let Some(variants) = f["stream_variants"].as_array() {
        // Go's output order varies (map iteration); any order it produced is
        // accepted.
        let produced = variants.iter().any(|v| {
            let lists: Vec<Vec<String>> = serde_json::from_str(v.as_str().unwrap()).unwrap();
            let flat: Vec<Vec<u8>> = lists.into_iter().flatten().map(String::into_bytes).collect();
            flat == actual
        });
        if produced {
            actual = expected.clone();
        }
    }
    if invents_max_tokens(client, upstream, f, bytes) {
        for out in &mut expected {
            gj::delete(out, "max_tokens");
        }
    }
    let mut errors = early;
    errors.extend(normalize(&mut actual, &dynamics, Some((start, end))));
    normalize(&mut expected, &dynamics, None);
    if actual != expected {
        let show = |v: &Vec<Vec<u8>>| {
            v.iter()
                .map(|o| String::from_utf8_lossy(o).into_owned())
                .collect::<Vec<_>>()
        };
        errors.push(format!("\n  go:   {:?}\n  rust: {:?}", show(&expected), show(&actual)));
    }
    errors
}

/// Owner ruling Q-H: Go's Chat and Gemini to Claude request translators send a guessed
/// `max_tokens` (32000, 64000 or the registry's) when the client set no limit. Rust sends
/// none; the Claude executor fills the `model-catalog` default or the registered limit.
fn invents_max_tokens(client: Format, upstream: Format, f: &Value, bytes: bool) -> bool {
    let request = matches!(f["path"].as_str(), Some("request" | "request_compat"));
    if !request || upstream != Format::Claude {
        return false;
    }
    let input = field(&f["input"], bytes);
    let set = |path: &str| {
        let value = gj::get(&input, path);
        value.exists() && value.kind != gj::Kind::Null
    };
    match client {
        Format::OpenAI => !set("max_tokens") && !set("max_completion_tokens"),
        Format::Gemini => !gj::get(&input, "generationConfig.maxOutputTokens").exists(),
        _ => false,
    }
}

/// Pair fixtures (recorded at 6fecc6e) whose behaviour a later Go commit changed, each
/// replayed at v8.0.35 by the named golden instead.
const SUPERSEDED: &[(&str, &str)] = &[(
    "claude->antigravity tools/schema/11",
    "the v8.0.35 schema cleaner (a0fd8448, c558d320): ck-wire gemini_schema.json.gz; \
         the same fixture recorded at v8.0.35 matches",
)];

/// Fixtures whose Go output an owner ruling replaced, with the ruling. Every listed fixture
/// must still fail, so an entry cannot outlive the difference it records.
const RULED: &[(&str, &[&str], &str)] = &[
    (
        "claude->antigravity",
        &[
            "claude-antigravity/seed-cache",
            "claude-antigravity/sig/cache-hit@claude-sonnet-4-6",
            "claude-antigravity/sig/cache-hit@claude-opus-4-6-thinking",
            "claude-antigravity/sig/empty-text@claude-sonnet-4-6",
            "claude-antigravity/sig/empty-text@claude-opus-4-6-thinking",
            "claude-antigravity/sig/native@claude-sonnet-4-6",
            "claude-antigravity/sig/native@claude-opus-4-6-thinking",
            "claude-antigravity/sig/gpt@claude-sonnet-4-6",
            "claude-antigravity/sig/gpt@claude-opus-4-6-thinking",
            "antigravity-claude/thinking@claude-sonnet-4-6",
            "antigravity-claude/non-stream/0@claude-sonnet-4-6",
            "TestConvertClaudeRequestToAntigravity_ThinkingBlocks:973",
            "TestConvertClaudeRequestToAntigravity_BypassModeNormalizesESignature:1349",
            "TestConvertClaudeRequestToAntigravity_BypassModePreservesShortValidSignature:1385",
            "TestConvertClaudeRequestToAntigravity_CacheModeAcceptsNativeSignature:1470",
            "TestConvertClaudeRequestToAntigravity_ToolUse_DoesNotReuseThinkingSignature:2068",
            "TestConvertClaudeRequestToAntigravity_ReorderThinking:2106",
            "TestConvertClaudeRequestToAntigravity_ReorderThinkingAndTextBeforeFunctionCall:2313",
            "TestConvertClaudeRequestToAntigravity_ClaudeThinkingPreservesToolResultAdjacency:2499",
            "TestConvertClaudeRequestToAntigravity_TrailingSignedThinking_Kept:2843",
            "TestConvertClaudeRequestToAntigravity_BypassMode_KeepsNonEmptyThinking:3644",
            "TestConvertAntigravityResponseToClaude_PreservesClaudeThoughtAndToolSignatures:893",
            "TestConvertAntigravityResponseToClaude_PreservesClaudeThoughtAndToolSignatures:907",
            "TestConvertAntigravityResponseToClaude_EmitsNativeSignaturesWithoutProviderPrefixes:1403",
            "TestConvertAntigravityResponseToClaude_EmitsNativeSignaturesWithoutProviderPrefixes:1438",
            "TestConvertAntigravityResponseToClaude_TextAndSignatureInSameChunk:648:stream",
            "TestConvertAntigravityResponseToClaude_SignatureOnlyChunk:706:stream",
            "TestConvertAntigravityResponseToClaude_SignatureOnlyChunkWithoutThoughtFlag:757:stream",
            "TestConvertAntigravityResponseToClaude_PreservesClaudeThoughtAndToolSignatures:914:stream",
            "TestConvertAntigravityResponseToClaude_EmitsNativeSignaturesWithoutProviderPrefixes:1425:stream",
        ],
        "Settled 68 (docs/OPEN-QUESTIONS.md): a Claude model's thinking and tool-call signatures pass between client \
     and upstream unchanged, and no cached signature fills an unsigned block; \
     ck-exec tests/exec_antigravity.rs pins the ruled behaviour",
    ),
    (
        "gemini->antigravity",
        &[
            "gemini-antigravity/claude/claude#/claude-sonnet-4-6",
            "gemini-antigravity/claude/claude#/Claude-Opus-4-6-Thinking",
            "gemini-antigravity/claude/parts/claude-sonnet-4-6",
            "gemini-antigravity/claude/parts/Claude-Opus-4-6-Thinking",
            "TestConvertGeminiRequestToAntigravity_ClaudeModelNormalizesStrictClaudeThoughtSignature:127",
        ],
        "Settled 68 (docs/OPEN-QUESTIONS.md): a Claude model's thought signature goes upstream as the \
         client holds it, without the double-layer rewrite",
    ),
    (
        "openai-response->antigravity",
        &[
            "responses-antigravity/claude/mixed@claude-sonnet-4-6",
            "responses-antigravity/claude/mixed@Claude-Opus-4-6-Thinking",
            "responses-antigravity/envelope/claude/mixed@claude-sonnet-4-6",
            "responses-antigravity/envelope/claude/mixed@Claude-Opus-4-6-Thinking",
            "responses-antigravity/claude/role-items@claude-sonnet-4-6",
            "responses-antigravity/claude/role-items@Claude-Opus-4-6-Thinking",
            "TestConvertOpenAIResponsesRequestToAntigravity_ClaudeReasoningKeepsClaudeSignature:59",
            "TestConvertOpenAIResponsesRequestToAntigravity_EmptyClaudeReasoningDoesNotShiftLaterSignature:202",
            "TestConvertOpenAIResponsesRequestToAntigravity_EmptyClaudeReasoningBeforeFunctionDoesNotShiftLaterSignature:239",
        ],
        "Settled 68 (docs/OPEN-QUESTIONS.md): a reasoning item's Claude signature goes upstream as the \
         client holds it, without the double-layer rewrite; ck-exec tests/exec_antigravity.rs pins it",
    ),
];

#[test]
fn reference_goldens() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pairs");
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    assert!(!files.is_empty());
    let mut failures = vec![];
    let mut total = 0;
    let mut ruled = 0;
    // Per pending entry: fixtures matched, and how many of them failed.
    let mut pending_matched = vec![0; PENDING.len()];
    let mut pending_failed = vec![0; PENDING.len()];
    for file in files {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let client = Format::parse(doc["client"].as_str().unwrap()).unwrap();
        let upstream = Format::parse(doc["upstream"].as_str().unwrap()).unwrap();
        if pair(client, upstream).is_none() {
            failures.push(format!("{}: pair not registered", file.display()));
            continue;
        }
        assert_eq!(
            token_count(client, upstream).is_some(),
            doc["token_count"].as_bool().unwrap(),
            "{client:?}->{upstream:?}"
        );
        let fixtures = doc["fixtures"].as_array().unwrap();
        assert!(
            fixtures.len() > 20,
            "fixture generation lost cases for {}",
            file.display()
        );
        // PENDING keys are exact names, so names must be unique within a pair.
        let mut names = std::collections::HashSet::new();
        for f in fixtures {
            total += 1;
            if !names.insert(f["name"].as_str().unwrap()) {
                failures.push(format!("{}: duplicate fixture name {}", file.display(), f["name"]));
            }
            let bytes = f["bytes"].as_bool().unwrap_or(false);
            let name = format!(
                "{}->{} {}",
                client.as_str(),
                upstream.as_str(),
                f["name"].as_str().unwrap()
            );
            if SUPERSEDED.iter().any(|(n, _)| *n == name) {
                continue;
            }
            let errors = check(client, upstream, f, bytes, false);
            let pair_name = format!("{}->{}", client.as_str(), upstream.as_str());
            if RULED
                .iter()
                .any(|(p, names, _)| *p == pair_name && names.contains(&f["name"].as_str().unwrap()))
            {
                ruled += 1;
                if errors.is_empty() {
                    failures.push(format!("{name}: matches Go again; remove it from RULED"));
                }
                continue;
            }
            let pending = pending(&format!("{}->{}", client.as_str(), upstream.as_str()), f);
            if let Some(i) = pending {
                pending_matched[i] += 1;
            }
            if !errors.is_empty() {
                match pending {
                    Some(i) => pending_failed[i] += 1,
                    None => failures.push(format!("{name}: {}", errors.join("; "))),
                }
            }
        }
    }
    let listed: usize = RULED.iter().map(|(_, names, _)| names.len()).sum();
    if ruled != listed {
        failures.push(format!("RULED lists {listed} fixtures but {ruled} exist"));
    }
    let keys = PENDING.iter().map(|(pair, key, _)| format!("{pair} {key}"));
    for ((key, matched), failed) in keys.zip(&pending_matched).zip(&pending_failed) {
        if *matched == 0 {
            failures.push(format!("{key}: pending entry matches no fixture"));
        } else if failed != matched {
            failures.push(format!(
                "{key}: pending entry matches {matched} fixtures but only {failed} fail; narrow or remove it"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {total} fixtures failed:\n{}",
        failures.len(),
        failures[..failures.len().min(400)].join("\n")
    );
}
