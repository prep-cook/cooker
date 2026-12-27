use serde_json::{Value, json};

use super::*;

#[test]
fn many_reasoning_items_lose_their_nulls_and_merge_in_one_pass() {
    let mut input = vec![json!({"type": "reasoning", "id": "a", "content": null, "summary": []})];
    input.extend((0..30_000).map(|i| json!({"type": "reasoning", "content": null, "summary": [{"text": i}]})));
    for _ in 0..20_000 {
        input.push(json!({"type": "message", "content": null}));
        input.push(json!({"type": "reasoning", "id": "b", "encrypted_content": null, "summary": []}));
    }
    let body = serde_json::to_vec(&json!({"input": input})).unwrap();
    let out: Value = serde_json::from_slice(&normalize_input_reasoning_items(body)).unwrap();
    let out = out["input"].as_array().unwrap();
    assert_eq!(out.len(), 40_001);
    let summary: Vec<Value> = (0..30_000).map(|i| json!({"text": i})).collect();
    assert_eq!(out[0], json!({"type": "reasoning", "id": "a", "summary": summary}));
    assert_eq!(out[1], json!({"type": "message", "content": null}));
    assert_eq!(out[2], json!({"type": "reasoning", "id": "b", "summary": []}));
}
