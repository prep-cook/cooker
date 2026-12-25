//! The request bodies: a synthetic coding-agent conversation of a given size.

use serde_json::{Value, json};

use crate::MODEL;

const WORDS: &str = "the function returns early when the buffer is empty so callers must check the length \
    before reading and the parser keeps a cursor into the source while the tokenizer emits spans \
    for identifiers numbers strings and punctuation which the resolver later binds to declarations ";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn text(&mut self, n: usize) -> String {
        let mut out = String::with_capacity(n + WORDS.len());
        while out.len() < n {
            let i = (self.next() % (WORDS.len() as u64 - 40)) as usize;
            out.push_str(&WORDS[i..]);
            out.push_str(&format!(" {} ", self.next() % 1_000_000_007));
        }
        out.truncate(n);
        out
    }
}

/// A coding-agent conversation of `size` bytes (within a few bytes), shaped like
/// bench/messages: a system prompt with a cache breakpoint, tools, then assistant turns
/// (signed thinking, text, tool_use) and user tool_result turns, and a final user text
/// padded to the size. `{ID}` marks the request.
pub fn conversation(size: usize) -> String {
    if std::env::var("MEDIA").as_deref() == Ok("1") {
        use base64::Engine;
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        let raw: Vec<u8> = (0..size * 3 / 4).map(|_| r.next() as u8).collect();
        return json!({"model":MODEL,"max_tokens":32,"stream":true,
        "messages":[{"role":"user","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png",
                "data":base64::engine::general_purpose::STANDARD.encode(raw)}},
            {"type":"text","text":"lat-req-{ID}","cache_control":{"type":"ephemeral"}}
        ]}]})
        .to_string();
    }
    let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ size as u64);
    let system_len = (size / 5).clamp(600, 18_000);
    let system = json!([
        {"type": "text", "text": format!("You are a coding agent working in the user's repository. {}", r.text(system_len / 3))},
        {"type": "text", "text": r.text(system_len * 2 / 3), "cache_control": {"type": "ephemeral"}},
    ]);
    let tool_count = (size / 8_000).clamp(1, 24);
    let tools: Vec<Value> = (0..tool_count)
        .map(|i| {
            json!({
                "name": format!("tool_{i:02}"),
                "description": r.text(900),
                "input_schema": {"type": "object", "properties": {
                    "path": {"type": "string", "description": r.text(120)},
                    "content": {"type": "string", "description": r.text(120)},
                    "limit": {"type": "integer"},
                }, "required": ["path"]},
            })
        })
        .collect();
    let render = |messages: &[Value], tail: &str| {
        let mut messages = messages.to_vec();
        messages.push(json!({"role": "user", "content": [{"type": "text", "text": format!("{tail} lat-req-{{ID}}")}]}));
        serde_json::to_string(&json!({
            "model": MODEL,
            "max_tokens": 32000,
            "stream": true,
            "thinking": {"type": "enabled", "budget_tokens": 16000},
            "metadata": {"user_id": "user_bench_account__session_0123456789abcdef"},
            "system": system,
            "tools": tools,
            "messages": messages,
        }))
        .unwrap()
    };
    let step = (size / 12).clamp(1_500, 25_000);
    let mut messages = vec![json!({"role": "user", "content": [{"type": "text", "text": r.text(300)}]})];
    let mut n = 0;
    while render(&messages, "").len() + step <= size {
        let id = format!("toolu_bench_{n}");
        let thinking = (step / 16).clamp(100, 1_500);
        let text = (step / 60).clamp(40, 400);
        messages.push(json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": r.text(thinking), "signature": "EqQBCkgIBRABGAIiQL".repeat(20)},
            {"type": "text", "text": r.text(text)},
            {"type": "tool_use", "id": id, "name": format!("tool_{:02}", n % tool_count), "input": {"path": "src/lib.rs"}},
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": r.text(step - thinking - text - 800)},
        ]}));
        n += 1;
    }
    let pad = size.saturating_sub(render(&messages, "").len());
    render(&messages, &r.text(pad))
}
