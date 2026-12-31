//! The identity read member by member, against the one read from the whole decoded body.

use base64::Engine;
use fastrand::Rng;

use super::*;

fn array(value: Option<&GoValue>) -> &[GoValue] {
    match value {
        Some(GoValue::Array(items)) => items,
        _ => &[],
    }
}

/// [`derive_id`] by decoding all of the body into Go's map first.
fn reference(format: Format, payload: &[u8], caller_scope: &str) -> String {
    let body = match GoValue::parse_f64(payload) {
        Some(GoValue::Null) => Object::new(),
        Some(value) => match value.into_object() {
            Ok(body) => body,
            Err(_) => return String::new(),
        },
        None => return String::new(),
    };
    let gemini = matches!(format, Format::Gemini | Format::Antigravity);
    let request = match body.get("request") {
        Some(GoValue::Object(request)) if gemini => request,
        _ => &body,
    };
    let resource = if gemini {
        string_field(request, &["cachedContent", "cached_content"])
    } else {
        String::new()
    };
    let (instructions, user) = match format {
        Format::Gemini | Format::Antigravity => whole_gemini(request),
        Format::Interactions => whole_interactions(&body),
        Format::OpenAIResponse | Format::Codex => whole_responses(&body),
        Format::Claude => whole_messages(&body, true),
        Format::OpenAI => whole_messages(&body, false),
    };
    hash_root(format, caller_scope, &instructions, &user, &resource)
}

fn whole_messages(body: &Object, top_level_system: bool) -> Root {
    let mut instructions = Vec::new();
    if top_level_system && let Some(system) = body.get("system") {
        append_instruction(&mut instructions, system);
    }
    for message in array(body.get("messages")) {
        let GoValue::Object(message) = message else {
            continue;
        };
        let content = message.get("content").unwrap_or(&NULL);
        match lower(message.get("role")).as_str() {
            "system" | "developer" => append_instruction(&mut instructions, content),
            "user" => {
                let user = parts(content);
                if !user.is_empty() {
                    return (instructions, user);
                }
            }
            _ => {}
        }
    }
    (instructions, Vec::new())
}

fn whole_responses(body: &Object) -> Root {
    let mut instructions = Vec::new();
    if let Some(value) = body.get("instructions") {
        append_instruction(&mut instructions, value);
    }
    if let Some(input @ GoValue::String(_)) = body.get("input") {
        return (instructions, parts(input));
    }
    for item in array(body.get("input")) {
        let GoValue::Object(item) = item else {
            continue;
        };
        let content = item.get("content").unwrap_or(&NULL);
        match lower(item.get("role")).as_str() {
            "system" | "developer" => append_instruction(&mut instructions, content),
            "user" => {
                let user = parts(content);
                if !user.is_empty() {
                    return (instructions, user);
                }
            }
            _ => {}
        }
    }
    (instructions, Vec::new())
}

fn whole_gemini(body: &Object) -> Root {
    let mut instructions = Vec::new();
    if let Some(value) = first_field(body, &["systemInstruction", "system_instruction"]) {
        append_instruction(&mut instructions, content_value(value));
    }
    for content in array(body.get("contents")) {
        let GoValue::Object(object) = content else {
            continue;
        };
        if lower(object.get("role")) != "user" {
            continue;
        }
        let user = parts(content_value(content));
        if !user.is_empty() {
            return (instructions, user);
        }
    }
    (instructions, Vec::new())
}

fn whole_interactions(body: &Object) -> Root {
    let mut instructions = Vec::new();
    if let Some(value) = first_field(body, &["system_instruction", "systemInstruction"]) {
        append_instruction(&mut instructions, content_value(value));
    }
    let Some(input) = body.get("input") else {
        return (instructions, Vec::new());
    };
    if let GoValue::String(_) = input {
        return (instructions, parts(input));
    }
    for entry in flatten_interaction_entries(input) {
        let step = match &entry {
            GoValue::String(_) => return (instructions, parts(&entry)),
            GoValue::Object(step) => step,
            _ => continue,
        };
        let role = lower(step.get("role"));
        let kind = lower(step.get("type"));
        if matches!(role.as_str(), "system" | "developer")
            || matches!(kind.as_str(), "system_instruction" | "developer_instruction")
        {
            append_instruction(&mut instructions, content_value(&entry));
            continue;
        }
        if role == "user" || kind == "user_input" || (matches!(kind.as_str(), "message" | "") && role.is_empty()) {
            return (instructions, parts(content_value(&entry)));
        }
    }
    (instructions, Vec::new())
}

const FORMATS: [Format; 7] = [
    Format::OpenAI,
    Format::OpenAIResponse,
    Format::Claude,
    Format::Gemini,
    Format::Codex,
    Format::Antigravity,
    Format::Interactions,
];

/// Object keys, escaped spellings of them included.
const KEYS: &[&str] = &[
    "messages",
    "input",
    "contents",
    "system",
    "instructions",
    "systemInstruction",
    "system_instruction",
    "request",
    "cachedContent",
    "cached_content",
    "role",
    "content",
    "parts",
    "type",
    "text",
    "steps",
    "image_url",
    "inlineData",
    "file_data",
    "source",
    "media_type",
    "url",
    "data",
    "cache_control",
    "other",
    r"messag\u0065s",
    r"\u0069nput",
    r"r\u006fle",
    r"conten\u0074s",
    r"inpu\ud800t",
    r"inpu\ud800\u0074",
];

/// Pieces of string bodies: escapes, lone and paired surrogates, invalid UTF-8.
const PIECES: &[&[u8]] = &[
    b"hi",
    b" ",
    b"<&>",
    "é😀\u{2028}".as_bytes(),
    br#"\n\t\"\\\/"#,
    br"\u0041\u0000",
    br"\ud800",
    br"\udc00",
    br"\ud83d\ude00",
    br"\ud800\u0041",
    b"\xff",
    b"\xc3",
    b"\xe0\xa0",
    b"a long run of plain text that goes past the fifty runes of an instruction",
];

const ROLES: &[&str] = &[
    "user",
    "system",
    "developer",
    "assistant",
    "model",
    " User ",
    "tool",
    "",
];
const TYPES: &[&str] = &[
    "message",
    "user_input",
    "system_instruction",
    "developer_instruction",
    "function_call",
    "BASE64",
    "",
];
const NUMBERS: &[&str] = &["0", "-1.5e3", "1E2", "12345678901234567890", "1e-999", "0.1", "1e+21"];

fn pick<T: Copy>(rng: &mut Rng, list: &[T]) -> T {
    list[rng.usize(..list.len())]
}

fn string(rng: &mut Rng, out: &mut Vec<u8>) {
    out.push(b'"');
    for _ in 0..rng.usize(..4) {
        out.extend_from_slice(pick(rng, PIECES));
    }
    out.push(b'"');
}

/// The messages of a conversation under `key`, else the parts of one.
fn list(rng: &mut Rng, out: &mut Vec<u8>, key: &str, depth: usize) {
    out.push(b'[');
    for i in 0..rng.usize(..5) {
        if i > 0 {
            out.push(b',');
        }
        if rng.u8(..5) == 0 {
            value(rng, out, "", depth + 1);
        } else if matches!(key, "messages" | "input" | "contents" | "steps") {
            let content = if key == "contents" { "parts" } else { "content" };
            object(rng, out, depth + 1, &["role", content], &["type", "steps", "content"]);
        } else {
            let likely = ["type", "image_url", "inlineData", "source", "cache_control", "content"];
            object(rng, out, depth + 1, &["text"], &likely);
        }
    }
    out.extend_from_slice(b" ]");
}

/// An object that mostly has the `usual` members, among others that may repeat them.
fn object(rng: &mut Rng, out: &mut Vec<u8>, depth: usize, usual: &[&'static str], likely: &[&'static str]) {
    let mut keys: Vec<&str> = usual.iter().copied().filter(|_| rng.u8(..8) != 0).collect();
    for _ in 0..rng.usize(..3) {
        keys.push(if rng.bool() { pick(rng, likely) } else { pick(rng, KEYS) });
    }
    rng.shuffle(&mut keys);
    out.push(b'{');
    for (i, key) in keys.into_iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b" ,\n");
        }
        out.push(b'"');
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(b"\": ");
        value(rng, out, key, depth + 1);
    }
    out.push(b'}');
}

/// A value that mostly has the type `key` asks for.
fn value(rng: &mut Rng, out: &mut Vec<u8>, key: &str, depth: usize) {
    let odd = depth > 4 || rng.u8(..6) == 0;
    let quoted = |out: &mut Vec<u8>, s: &str| out.extend_from_slice(format!("\"{s}\"").as_bytes());
    match key {
        "role" if !odd && rng.bool() => quoted(out, "user"),
        "role" if !odd => quoted(out, pick(rng, ROLES)),
        "type" if !odd => quoted(out, pick(rng, TYPES)),
        "messages" | "input" | "contents" | "steps" if !odd => list(rng, out, key, depth),
        "content" | "parts" if !odd && rng.bool() => list(rng, out, key, depth),
        "content" | "parts" | "text" if !odd => string(rng, out),
        "request" if !odd => object(rng, out, depth, &["contents"], &["systemInstruction", "cachedContent"]),
        _ => match rng.u8(..if depth > 4 { 5 } else { 7 }) {
            0 | 1 => string(rng, out),
            2 => out.extend_from_slice(pick(rng, &["null", "true", "false"]).as_bytes()),
            3 if rng.u8(..12) == 0 => out.extend_from_slice(pick(rng, &["1e999", "-1e400"]).as_bytes()),
            3 => out.extend_from_slice(pick(rng, NUMBERS).as_bytes()),
            4 => string(rng, out),
            5 => list(rng, out, key, depth),
            _ => object(
                rng,
                out,
                depth,
                &["text"],
                &["content", "url", "data", "source", "type"],
            ),
        },
    }
}

fn assert_same(payload: &[u8]) -> usize {
    FORMATS
        .iter()
        .filter(|&&format| {
            let expected = reference(format, payload, "scope");
            let actual = derive_id(format, payload, "scope");
            assert_eq!(actual, expected, "{format:?} {}", String::from_utf8_lossy(payload));
            !expected.is_empty()
        })
        .count()
}

#[test]
fn identities_match_the_whole_decode_on_generated_bodies() {
    let mut rng = Rng::with_seed(0x5e55);
    let mut named = 0;
    for _ in 0..6000 {
        let mut body = Vec::new();
        let conversation = pick(&mut rng, &["messages", "input", "contents", "request"]);
        let likely = [
            "system",
            "instructions",
            "systemInstruction",
            "cachedContent",
            conversation,
        ];
        object(&mut rng, &mut body, 0, &[conversation], &likely);
        match rng.u8(..20) {
            0 => body.truncate(rng.usize(..body.len())),
            1 => {
                let at = rng.usize(..body.len());
                body[at] = pick(&mut rng, b"\"\\{}[],:1\x0c\x01 ");
            }
            _ => {}
        }
        named += assert_same(&body);
    }
    assert!(named > 3000, "too few bodies reach a user input: {named}");
}

#[test]
fn identities_match_the_whole_decode_on_edge_bodies() {
    let user = r#""messages":[{"role":"user","content":"hi"}]"#;
    let mut bodies: Vec<String> = [
        "",
        "null",
        "[]",
        "\"x\"",
        "{}",
        "{",
        "\u{c}{}",
        r#"{"messages":[{"role":"user","content":""},{"role":"user","content":[]},{"role":"user","content":"b"}]}"#,
        r#"{"messages":[{"role":"system","content":"a"},{"role":"developer","content":"b"},{"role":"user","content":"c"}]}"#,
        r#"{"messages":[{"role":"user","content":"a"}],"messages":[{"role":"user","content":"b"}]}"#,
        r#"{"messages":[{"role":"user","content":"a"}],"messages":null}"#,
        r#"{"messages":[{"role":"user","content":"a","n":1e999}]}"#,
        r#"{"request":{"contents":[{"role":"user","parts":[{"text":"a"}]}]},"request":{"cachedContent":" c "}}"#,
        r#"{"request":1,"contents":[{"role":"user","parts":[{"text":"a"}]}],"cachedContent":7,"cached_content":"c"}"#,
        r#"{"input":{"steps":[{"role":"user","content":"a"}]}}"#,
        r#"{"input":[{"role":"user","steps":[{"content":"a"}]}]}"#,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    // Members after the conversation that decide whether there is an identity at all.
    for tail in [
        r#""x":1e999"#,
        r#""x":1e308"#,
        r#""x":-1.5E-3"#,
        r#""x":"1e999""#,
        r#""x":01"#,
    ] {
        bodies.push(format!("{{{user},{tail}}}"));
    }
    let digits = "9".repeat(400);
    bodies.push(format!("{{{user},\"x\":{digits}}}"));
    // Go's limit of 10,000 open containers, the body itself included.
    for open in [9_999, 10_000] {
        let (a, b) = ("[".repeat(open), "]".repeat(open));
        bodies.push(format!("{{{user},\"x\":{a}{b}}}"));
    }
    let named: usize = bodies.iter().map(|body| assert_same(body.as_bytes())).sum();
    assert!(named > 0);
}

#[test]
fn identities_match_the_whole_decode_on_recorded_requests() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/session_go.json")).unwrap();
    let cases = fixture["session"].as_array().unwrap();
    let mut payloads: Vec<Vec<u8>> = cases
        .iter()
        .map(|case| case["payload"].as_str().unwrap().into())
        .collect();
    // The requests the prefix matcher's recordings were made from.
    let packed = include_bytes!("../../tests/fixtures/lcp_go.jsonl.zst");
    for line in String::from_utf8(zstd::stream::decode_all(&packed[..]).unwrap())
        .unwrap()
        .lines()
    {
        let record: serde_json::Value = serde_json::from_str(line).unwrap();
        if record["op"] == "extract" {
            let payload = record["payload"].as_str().unwrap_or_default();
            payloads.push(base64::engine::general_purpose::STANDARD.decode(payload).unwrap());
        }
    }
    let named: usize = payloads.iter().map(|payload| assert_same(payload)).sum();
    assert!(payloads.len() > 130 && named > 100, "{} {named}", payloads.len());
}

/// Rounds after the first user input are neither decoded nor copied.
#[test]
fn an_identity_allocates_the_same_for_a_longer_conversation() {
    let allocated = |format: Format, payload: &str| {
        let before = crate::alloc_count::bytes();
        assert!(!derive_id(format, payload.as_bytes(), "scope").is_empty());
        crate::alloc_count::bytes() - before
    };
    let body = |member: &str, first: &str, round: &str, rounds: usize| {
        format!(
            r#"{{"{member}":[{first}{}],"model":"m"}}"#,
            format!(",{round}").repeat(rounds)
        )
    };
    let message = r#"{"role":"user","content":"hi"}"#;
    let call = r#"{"type":"function_call_output","call_id":"c","output":"o\n","n":1.5}"#;
    let turn = r#"{"role":"model","parts":[{"text":"a\n"}]}"#;
    for (format, member, first, round) in [
        (Format::Claude, "messages", message, call),
        (Format::OpenAI, "messages", message, call),
        (Format::OpenAIResponse, "input", message, call),
        (Format::Interactions, "input", message, call),
        (
            Format::Gemini,
            "contents",
            r#"{"role":"user","parts":[{"text":"hi"}]}"#,
            turn,
        ),
    ] {
        let (short, long) = (body(member, first, round, 10), body(member, first, round, 1000));
        assert_eq!(allocated(format, &long), allocated(format, &short), "{format:?}");
    }
}
