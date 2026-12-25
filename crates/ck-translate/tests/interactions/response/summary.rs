use super::INPUT;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

fn masked_id(id: &str) -> Value {
    let upstream = !id.is_empty() && INPUT.with(|i| i.borrow().contains(&format!("\"{id}\"")));
    if upstream { json!(id) } else { json!("<generated>") }
}

fn put(m: &mut Map<String, Value>, k: &str, v: Value) {
    if !v.is_null() {
        m.insert(k.into(), v);
    }
}

fn args_value(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!(raw))
}

/// Chat output by meaning.
fn chat_summary(values: &[Value]) -> Value {
    let (mut text, mut reasoning) = (String::new(), String::new());
    let mut calls: BTreeMap<i64, (Value, Value, String)> = BTreeMap::new();
    let mut m = Map::new();
    let mut finish = Value::Null;
    for v in values {
        if let Some(e) = v.get("error") {
            put(&mut m, "error", json!(e.is_object()));
            continue;
        }
        if let Some(id) = v["id"].as_str() {
            m.insert("id".into(), masked_id(id));
        }
        put(&mut m, "model", v["model"].clone());
        put(&mut m, "environment_id", v["environment_id"].clone());
        if !v["usage"].is_null() {
            m.insert("usage".into(), v["usage"].clone());
        }
        let choice = &v["choices"][0];
        if choice.is_null() {
            continue;
        }
        if !choice["finish_reason"].is_null() {
            finish = choice["finish_reason"].clone();
        }
        let part = if choice["message"].is_object() {
            &choice["message"]
        } else {
            &choice["delta"]
        };
        text.push_str(part["content"].as_str().unwrap_or(""));
        reasoning.push_str(part["reasoning_content"].as_str().unwrap_or(""));
        for (n, call) in part["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let index = call["index"].as_i64().unwrap_or(n as i64);
            let entry = calls.entry(index).or_insert((Value::Null, Value::Null, String::new()));
            if let Some(id) = call["id"].as_str() {
                entry.0 = masked_id(id);
            }
            if let Some(name) = call["function"]["name"].as_str() {
                entry.1 = json!(name);
            }
            entry.2.push_str(call["function"]["arguments"].as_str().unwrap_or(""));
        }
    }
    put(&mut m, "text", if text.is_empty() { Value::Null } else { json!(text) });
    put(
        &mut m,
        "reasoning",
        if reasoning.is_empty() {
            Value::Null
        } else {
            json!(reasoning)
        },
    );
    let calls: Vec<Value> = calls
        .into_values()
        .map(|(id, name, args)| json!({"id": id, "name": name, "arguments": args_value(&args)}))
        .collect();
    if !calls.is_empty() {
        m.insert("calls".into(), json!(calls));
    }
    put(&mut m, "finish", finish);
    Value::Object(m)
}

/// Anthropic output by meaning: the blocks in order with their accumulated content.
fn claude_summary(values: &[Value]) -> Value {
    let mut m = Map::new();
    let mut blocks: BTreeMap<i64, Map<String, Value>> = BTreeMap::new();
    let mut partial: BTreeMap<i64, String> = BTreeMap::new();
    let mut usage = Map::new();
    let mut stop = Value::Null;
    let add_block = |blocks: &mut BTreeMap<i64, Map<String, Value>>, index: i64, b: &Value| {
        let mut block = Map::new();
        for k in ["type", "text", "thinking", "signature", "id", "name", "input"] {
            if let Some(v) = b.get(k) {
                let v = if k == "id" {
                    masked_id(v.as_str().unwrap_or(""))
                } else {
                    v.clone()
                };
                block.insert(k.into(), v);
            }
        }
        blocks.insert(index, block);
    };
    for v in values {
        match v["type"].as_str() {
            Some("message") => {
                m.insert("id".into(), masked_id(v["id"].as_str().unwrap_or("")));
                put(&mut m, "model", v["model"].clone());
                for (i, b) in v["content"].as_array().into_iter().flatten().enumerate() {
                    add_block(&mut blocks, i as i64, b);
                }
                stop = v["stop_reason"].clone();
                if let Some(u) = v["usage"].as_object() {
                    usage.extend(u.clone());
                }
            }
            Some("message_start") => {
                let msg = &v["message"];
                m.insert("id".into(), masked_id(msg["id"].as_str().unwrap_or("")));
                put(&mut m, "model", msg["model"].clone());
                if let Some(u) = msg["usage"].as_object() {
                    usage.extend(u.clone());
                }
            }
            Some("content_block_start") => {
                add_block(&mut blocks, v["index"].as_i64().unwrap_or(0), &v["content_block"]);
            }
            Some("content_block_delta") => {
                merge_claude_delta(&mut blocks, &mut partial, v);
            }
            Some("message_delta") => {
                stop = v["delta"]["stop_reason"].clone();
                if let Some(u) = v["usage"].as_object() {
                    usage.extend(u.clone());
                }
            }
            Some("error") => put(&mut m, "error", json!(true)),
            _ => {}
        }
    }
    for (index, raw) in partial {
        if let Some(block) = blocks.get_mut(&index) {
            block.insert("input".into(), args_value(&raw));
        }
    }
    let blocks: Vec<Value> = blocks
        .into_values()
        .filter(|b| !(b.get("type") == Some(&json!("text")) && b.get("text") == Some(&json!(""))))
        .map(Value::Object)
        .collect();
    if !blocks.is_empty() {
        m.insert("blocks".into(), json!(blocks));
    }
    put(&mut m, "stop", stop);
    // Go wrote cache counts only when above zero.
    usage.retain(|k, v| !v.is_null() && !(k.starts_with("cache_") && v == &json!(0)));
    if !usage.is_empty() {
        m.insert("usage".into(), Value::Object(usage));
    }
    Value::Object(m)
}

fn merge_claude_delta(blocks: &mut BTreeMap<i64, Map<String, Value>>, partial: &mut BTreeMap<i64, String>, v: &Value) {
    let index = v["index"].as_i64().unwrap_or(0);
    let d = &v["delta"];
    let block = blocks.entry(index).or_default();
    for (kind, field) in [
        ("text_delta", "text"),
        ("thinking_delta", "thinking"),
        ("signature_delta", "signature"),
    ] {
        if d["type"] == kind {
            let old = block.get(field).and_then(Value::as_str).unwrap_or("").to_owned();
            block.insert(field.into(), json!(old + d[field].as_str().unwrap_or("")));
        }
    }
    if d["type"] == "input_json_delta" {
        partial
            .entry(index)
            .or_default()
            .push_str(d["partial_json"].as_str().unwrap_or(""));
    }
}

/// Gemini output by meaning: candidate 0's text, thoughts, calls and signatures.
fn gemini_summary(values: &[Value]) -> Value {
    let mut m = Map::new();
    let (mut text, mut thought) = (String::new(), String::new());
    let mut calls: Vec<Value> = vec![];
    let mut signatures: Vec<Value> = vec![];
    let mut finish = Value::Null;
    for v in values {
        if v.get("error").is_some() {
            put(&mut m, "error", json!(true));
            continue;
        }
        if let Some(id) = v["responseId"].as_str() {
            m.insert("id".into(), masked_id(id));
        }
        if !v["usageMetadata"].is_null() {
            let mut usage = v["usageMetadata"].clone();
            if let Some(u) = usage.as_object_mut() {
                // Go added a TEXT breakdown equal to the prompt count; it carries nothing more.
                u.remove("promptTokensDetails");
                u.remove("serviceTier");
            }
            m.insert("usage".into(), usage);
        }
        let candidate = &v["candidates"][0];
        if !candidate["finishReason"].is_null() {
            finish = candidate["finishReason"].clone();
        }
        for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
            if let Some(s) = part["thoughtSignature"].as_str() {
                signatures.push(json!(s));
            }
            if let Some(t) = part["text"].as_str() {
                if part["thought"] == true {
                    thought.push_str(t);
                } else {
                    text.push_str(t);
                }
            }
            if part["functionCall"].is_object() {
                let call = &part["functionCall"];
                calls.push(json!({"name": call["name"], "id": call["id"], "args": call["args"]}));
            }
        }
    }
    put(&mut m, "text", if text.is_empty() { Value::Null } else { json!(text) });
    put(
        &mut m,
        "thought",
        if thought.is_empty() {
            Value::Null
        } else {
            json!(thought)
        },
    );
    if !calls.is_empty() {
        m.insert("calls".into(), json!(calls));
    }
    if !signatures.is_empty() {
        m.insert("signatures".into(), json!(signatures));
    }
    put(&mut m, "finish", finish);
    Value::Object(m)
}

pub(super) fn summary(client: &str, values: &[Value]) -> Value {
    match client {
        "openai" => chat_summary(values),
        "claude" => claude_summary(values),
        _ => gemini_summary(values),
    }
}
