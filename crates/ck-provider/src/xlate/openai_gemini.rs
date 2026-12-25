//! Gemini request -> OpenAI Chat Completions request, and Chat Completions responses
//! back to Gemini (internal/translator/openai/gemini).

use std::collections::{BTreeMap, HashMap};

use crate::json::{self as gj, Kind, Res};
use sha2::{Digest, Sha256};

use crate::xlate::common::{go_lower, go_runes, is_gemini_thought_part, trim_space};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, ResponseCtx, gemini_gemini};

mod request;
use request::convert;

pub static PAIR: Registered = registered!(
    Gemini -> OpenAI,
    request: |ctx, body| Ok(convert(ctx.model, body, ctx.stream)),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: Some(gemini_gemini::token_count),
);

fn first_of<'a>(value: &Res<'a>, paths: [&str; 2]) -> Res<'a> {
    let first = value.get(paths[0]);
    if first.exists() { first } else { value.get(paths[1]) }
}

// ---------------------------------------------------------------------------------------
// Responses (openai_gemini_response.go)

/// mapOpenAIFinishReasonToGemini.
fn finish_reason(reason: &[u8]) -> &'static str {
    match reason {
        b"length" => "MAX_TOKENS",
        b"content_filter" => "SAFETY",
        _ => "STOP",
    }
}

/// extractReasoningTexts: strings, `text` fields and other scalars, flattened.
fn reasoning_texts(node: &Res<'_>, out: &mut Vec<Vec<u8>>) {
    if !node.exists() {
        return;
    }
    if node.is_array() {
        node.each(|_, value| {
            reasoning_texts(&value, out);
            true
        });
        return;
    }
    match node.kind {
        Kind::String => out.push(node.s.to_vec()),
        Kind::Json => {
            let text = node.get("text");
            let raw = trim_space(&node.raw);
            if text.exists() {
                out.push(text.bytes().into_owned());
            } else if !raw.is_empty() && !raw.starts_with(b"{") && !raw.starts_with(b"[") {
                out.push(raw.to_vec());
            }
        }
        _ => {}
    }
}

fn usage_count(usage: &Res<'_>, paths: &[&str]) -> Option<i64> {
    paths.iter().map(|p| usage.get(*p)).find(Res::exists).map(|v| v.int())
}

/// setGeminiUsageMetadataFromOpenAIUsage.
fn set_usage(out: &mut Vec<u8>, usage: &Res<'_>) {
    let prompt = usage_count(usage, &["prompt_tokens", "input_tokens"]);
    let completion = usage_count(usage, &["completion_tokens", "output_tokens"]);
    let total = usage_count(usage, &["total_tokens"]);
    if let Some(prompt) = prompt {
        gj::set_int(out, "usageMetadata.promptTokenCount", prompt);
    }
    if let Some(completion) = completion {
        gj::set_int(out, "usageMetadata.candidatesTokenCount", completion);
    }
    if let Some(total) = total {
        gj::set_int(out, "usageMetadata.totalTokenCount", total);
    } else if prompt.is_some() || completion.is_some() {
        gj::set_int(
            out,
            "usageMetadata.totalTokenCount",
            prompt.unwrap_or(0).wrapping_add(completion.unwrap_or(0)),
        );
    }
    let reasoning = usage_count(
        usage,
        &[
            "completion_tokens_details.reasoning_tokens",
            "output_tokens_details.reasoning_tokens",
        ],
    )
    .unwrap_or(0);
    if reasoning > 0 {
        gj::set_int(out, "usageMetadata.thoughtsTokenCount", reasoning);
    }
    let cached = usage_count(
        usage,
        &[
            "prompt_tokens_details.cached_tokens",
            "input_tokens_details.cached_tokens",
        ],
    )
    .unwrap_or(0);
    if cached > 0 {
        gj::set_int(out, "usageMetadata.cachedContentTokenCount", cached);
    }
}

#[derive(Default)]
struct Accumulator {
    id: Vec<u8>,
    name: Vec<u8>,
    arguments: Vec<u8>,
}

#[derive(Default)]
struct State {
    /// Tool calls by index.
    // ponytail: Go keeps these in a map and emits them in map order (random for two or
    // more calls); this emits them by tool index.
    calls: BTreeMap<i64, Accumulator>,
}

pub fn go_stream(_: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State::default())
}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        if trim_space(line) == b"[DONE]" {
            return Ok(vec![]);
        }
        let mut raw = line;
        if let Some(rest) = raw.strip_prefix(b"data:") {
            raw = trim_space(rest);
        }
        let root = gj::parse(raw);
        let choices = root.get("choices");
        if !choices.is_array() {
            return Ok(vec![]);
        }
        let model = root.get("model");
        if choices.array().is_empty() {
            let usage = root.get("usage");
            if !usage.exists() {
                return Ok(vec![]);
            }
            let mut out = br#"{"candidates":[],"usageMetadata":{}}"#.to_vec();
            if model.exists() {
                gj::set_str(&mut out, "model", model.bytes());
            }
            set_usage(&mut out, &usage);
            return Ok(vec![out]);
        }
        let mut results = vec![];
        for choice in choices.array() {
            let mut template = br#"{"candidates":[{"content":{"parts":[],"role":"model"},"index":0}]}"#.to_vec();
            if model.exists() {
                gj::set_str(&mut template, "model", model.bytes());
            }
            let delta = choice.get("delta");
            let mut chunks = vec![];
            let mut texts = vec![];
            reasoning_texts(&delta.get("reasoning_content"), &mut texts);
            for text in texts.iter().filter(|t| !t.is_empty()) {
                let mut chunk = template.clone();
                gj::set_bool(&mut chunk, "candidates.0.content.parts.0.thought", true);
                gj::set_str(&mut chunk, "candidates.0.content.parts.0.text", text);
                chunks.push(chunk);
            }
            let content = delta.get("content");
            if content.exists() && !content.bytes().is_empty() {
                let mut chunk = template.clone();
                gj::set_str(&mut chunk, "candidates.0.content.parts.0.text", content.bytes());
                chunks.push(chunk);
            }
            if !chunks.is_empty() {
                results.extend(chunks);
                continue;
            }
            let calls = delta.get("tool_calls");
            if calls.is_array() {
                for call in calls.array() {
                    let kind = call.get("type").bytes();
                    let function = call.get("function");
                    if (!kind.is_empty() && kind.as_ref() != b"function") || !function.exists() {
                        continue;
                    }
                    let id = call.get("id").bytes().into_owned();
                    let name = function.get("name").bytes().into_owned();
                    let accumulator = self
                        .calls
                        .entry(call.get("index").int())
                        .or_insert_with(|| Accumulator {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: vec![],
                        });
                    if !id.is_empty() {
                        accumulator.id = id;
                    }
                    if !name.is_empty() {
                        accumulator.name = name;
                    }
                    accumulator
                        .arguments
                        .extend_from_slice(&function.get("arguments").bytes());
                }
                continue;
            }
            let finish = choice.get("finish_reason");
            if finish.kind == Kind::String && !finish.s.is_empty() {
                gj::set_str(&mut template, "candidates.0.finishReason", finish_reason(&finish.s));
                for (part, accumulator) in std::mem::take(&mut self.calls).into_values().enumerate() {
                    let at = |field: &str| format!("candidates.0.content.parts.{part}.functionCall.{field}");
                    if !accumulator.id.is_empty() {
                        gj::set_str(&mut template, &at("id"), &accumulator.id);
                    }
                    gj::set_str(&mut template, &at("name"), &accumulator.name);
                    gj::set_raw(&mut template, &at("args"), args_object(&accumulator.arguments));
                }
                results.push(template);
                continue;
            }
            let usage = root.get("usage");
            if usage.exists() {
                set_usage(&mut template, &usage);
                results.push(template);
            }
        }
        Ok(results)
    }
}

/// ensurePart: the part at `index`, padding with empty objects.
fn part_at(parts: &mut Vec<Vec<u8>>, index: usize) -> Vec<u8> {
    while parts.len() <= index {
        parts.push(b"{}".to_vec());
    }
    parts[index].clone()
}

/// ConvertOpenAIResponseToGeminiNonStream: parts of every choice overlay one candidate.
pub fn non_stream(_: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let root = gj::parse(body);
    let mut out = br#"{"candidates":[{"content":{"parts":[],"role":"model"},"index":0}]}"#.to_vec();
    let model = root.get("model");
    if model.exists() {
        gj::set_str(&mut out, "model", model.bytes());
    }
    let choices = root.get("choices");
    if choices.is_array() {
        let mut parts: Vec<Vec<u8>> = vec![];
        for choice in choices.array() {
            let choice_index = choice.get("index").int();
            let message = choice.get("message");
            let role = message.get("role");
            if role.exists() && role.bytes().as_ref() == b"assistant" {
                gj::set_str(&mut out, "candidates.0.content.role", "model");
            }
            let mut index = 0;
            let mut texts = vec![];
            reasoning_texts(&message.get("reasoning_content"), &mut texts);
            for text in texts.iter().filter(|t| !t.is_empty()) {
                let mut part = part_at(&mut parts, index);
                gj::set_bool(&mut part, "thought", true);
                gj::set_str(&mut part, "text", text);
                parts[index] = part;
                index += 1;
            }
            let content = message.get("content");
            if content.exists() && !content.bytes().is_empty() {
                let mut part = part_at(&mut parts, index);
                gj::set_str(&mut part, "text", content.bytes());
                parts[index] = part;
                index += 1;
            }
            let calls = message.get("tool_calls");
            if calls.is_array() {
                for call in calls.array() {
                    if call.get("type").bytes().as_ref() != b"function" {
                        continue;
                    }
                    let function = call.get("function");
                    let mut part = part_at(&mut parts, index);
                    let id = call.get("id").bytes();
                    if !id.is_empty() {
                        gj::set_str(&mut part, "functionCall.id", &id);
                    }
                    gj::set_str(&mut part, "functionCall.name", function.get("name").bytes());
                    gj::set_raw(
                        &mut part,
                        "functionCall.args",
                        args_object(&function.get("arguments").bytes()),
                    );
                    parts[index] = part;
                    index += 1;
                }
            }
            let finish = choice.get("finish_reason");
            if finish.kind == Kind::String && !finish.s.is_empty() {
                gj::set_str(&mut out, "candidates.0.finishReason", finish_reason(&finish.s));
            }
            gj::set_int(&mut out, "candidates.0.index", choice_index);
        }
        if !parts.is_empty() {
            gj::set_raw(&mut out, "candidates.0.content.parts", gj::join(&parts));
        }
    }
    let usage = root.get("usage");
    if usage.exists() {
        set_usage(&mut out, &usage);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------
// Tolerant argument parsing (parseArgsToObjectRaw)

/// parseArgsToObjectRaw: a JSON object for function call arguments, recovering what it
/// can from malformed text.
fn args_object(arguments: &[u8]) -> Vec<u8> {
    let trimmed = trim_space(arguments);
    if trimmed.is_empty() || trimmed == b"{}" {
        return b"{}".to_vec();
    }
    if gj::valid(trimmed) {
        let parsed = gj::parse(trimmed);
        if parsed.is_object() {
            return parsed.raw.to_vec();
        }
    }
    tolerant_object(trimmed)
}

/// escapeSjsonPathKey.
fn escape_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len());
    for &c in key {
        if c == b'\\' || c == b'.' {
            out.push(b'\\');
        }
        out.push(c);
    }
    out
}

fn encode(runes: &[char]) -> Vec<u8> {
    runes.iter().collect::<String>().into_bytes()
}

fn json_space(c: char) -> bool {
    matches!(c, ' ' | '\n' | '\r' | '\t')
}

/// parseJSONStringRunes: the quoted token at `start` and the index after it (`None`:
/// unterminated).
fn string_token(runes: &[char], start: usize) -> (Vec<char>, Option<usize>) {
    let mut escaped = false;
    let mut i = start + 1;
    while i < runes.len() {
        let r = runes[i];
        if r == '\\' && !escaped {
            escaped = true;
            i += 1;
            continue;
        }
        if r == '"' && !escaped {
            return (runes[start..=i].to_vec(), Some(i + 1));
        }
        escaped = false;
        i += 1;
    }
    (runes[start..].to_vec(), None)
}

/// jsonStringTokenToRawString.
fn token_string(token: &[char]) -> Vec<u8> {
    let raw = encode(token);
    let parsed = gj::parse(&raw);
    if parsed.kind == Kind::String {
        return parsed.s.to_vec();
    }
    if raw.len() >= 2 && raw[0] == b'"' && raw[raw.len() - 1] == b'"' {
        return raw[1..raw.len() - 1].to_vec();
    }
    raw
}

/// captureBracketed: the bracketed segment at `start` (`None`: unterminated).
fn bracketed(runes: &[char], start: usize) -> Option<(Vec<u8>, usize)> {
    let open = runes[start];
    let close = if open == '{' { '}' } else { ']' };
    let (mut depth, mut in_string, mut escaped) = (0, false, false);
    let mut j = start;
    while j < runes.len() {
        let r = runes[j];
        if in_string {
            if r == '\\' && !escaped {
                escaped = true;
            } else {
                if r == '"' && !escaped {
                    in_string = false;
                }
                escaped = false;
            }
        } else if r == '"' {
            in_string = true;
        } else if r == open {
            depth += 1;
        } else if r == close {
            depth -= 1;
            if depth == 0 {
                return Some((encode(&runes[start..=j]), j + 1));
            }
        }
        j += 1;
    }
    None
}

/// tryParseNumber + sjson.SetBytes of the parsed int64, uint64 or float64.
fn set_number(out: &mut Vec<u8>, path: &[u8], token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    if let Ok(n) = token.parse::<i64>() {
        gj::set_int(out, path, n);
        return true;
    }
    if !token.starts_with('+')
        && let Ok(n) = token.parse::<u64>()
    {
        gj::set_raw(out, path, n.to_string());
        return true;
    }
    match gj::go_parse_float(token.as_bytes()) {
        Ok(f) => {
            gj::set_f64(out, path, f);
            true
        }
        Err(_) => false,
    }
}

/// tolerantParseJSONObjectRaw: key/value pairs recovered from the text between the
/// first `{` and the last `}`.
fn tolerant_object(s: &[u8]) -> Vec<u8> {
    let start = s.iter().position(|&c| c == b'{');
    let end = s.iter().rposition(|&c| c == b'}');
    let (Some(start), Some(end)) = (start, end) else {
        return b"{}".to_vec();
    };
    if start >= end {
        return b"{}".to_vec();
    }
    let runes: Vec<char> = go_runes(&s[start + 1..end]).collect();
    let n = runes.len();
    let mut i = 0;
    let mut result = b"{}".to_vec();
    while i < n {
        while i < n && (json_space(runes[i]) || runes[i] == ',') {
            i += 1;
        }
        if i >= n {
            break;
        }
        if runes[i] != '"' {
            while i < n && runes[i] != ',' {
                i += 1;
            }
            continue;
        }
        let (key_token, next) = string_token(&runes, i);
        let Some(next) = next else {
            break;
        };
        let key = escape_key(&token_string(&key_token));
        i = next;
        while i < n && json_space(runes[i]) {
            i += 1;
        }
        if i >= n || runes[i] != ':' {
            break;
        }
        i += 1;
        while i < n && json_space(runes[i]) {
            i += 1;
        }
        if i >= n {
            break;
        }
        match runes[i] {
            '"' => {
                let (token, next) = string_token(&runes, i);
                match next {
                    None => {
                        gj::set_str(&mut result, &key, "");
                        i = n;
                    }
                    Some(next) => {
                        gj::set_str(&mut result, &key, token_string(&token));
                        i = next;
                    }
                }
            }
            '{' | '[' => match bracketed(&runes, i) {
                None => i = n,
                Some((segment, next)) => {
                    if gj::valid(&segment) {
                        gj::set_raw(&mut result, &key, &segment);
                    } else {
                        gj::set_str(&mut result, &key, &segment);
                    }
                    i = next;
                }
            },
            _ => {
                let mut j = i;
                while j < n && runes[j] != ',' {
                    j += 1;
                }
                let raw: String = runes[i..j].iter().collect();
                let token = raw.trim_matches(|c: char| c.is_whitespace());
                match token {
                    "true" => {
                        gj::set_bool(&mut result, &key, true);
                    }
                    "false" => {
                        gj::set_bool(&mut result, &key, false);
                    }
                    "null" => {
                        gj::set_raw(&mut result, &key, b"null");
                    }
                    _ => {
                        if !set_number(&mut result, &key, token) {
                            gj::set_str(&mut result, &key, token);
                        }
                    }
                }
                i = j;
            }
        }
        while i < n && json_space(runes[i]) {
            i += 1;
        }
        if i < n && runes[i] == ',' {
            i += 1;
        }
    }
    result
}
