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

#[test]
fn xai_context_refusal_keeps_the_upstream_sentence_without_counts() {
    let message =
        "Failed to start sampling: [input_too_large] The prompt exceeds the window (many tokens > 500000 tokens)";
    let body = json!({"code":"invalid-argument","error":message}).to_string();
    let error = status_error(400, body.as_bytes());
    let detail = error.reported_error.unwrap().client.unwrap();
    assert_eq!(detail.message.as_deref(), Some(message));
    assert_eq!(detail.code, Some(json!("context_length_exceeded")));
}

#[test]
fn xai_status_errors_change_only_the_named_refusals() {
    use crate::classify::{credential_scoped, is_unauthorized, response_status};

    for status in [402, 403] {
        let error = status_error(
            status,
            br#"{"code":"personal-team-blocked:spending-limit","error":"You have run out of credits"}"#,
        );
        assert!(credential_scoped(&error));
        assert!(!is_unauthorized(&error));
        assert_eq!(response_status(&error), status);
        assert_eq!(error.retry_after, Some(Duration::from_secs(1800)));
    }
    for (status, body) in [
        (400, r#"{"code":"invalid-argument","error":"The prompt is too long"}"#),
        (403, r#"{"code":"forbidden","error":"You have run out of credits"}"#),
    ] {
        let error = status_error(status, body.as_bytes());
        assert_eq!(error.status, status);
        assert_eq!(error.body, body);
        assert!(!credential_scoped(&error));
        assert!(error.reported_error.is_none());
        assert_eq!(error.retry_after, None);
    }
    let bad = status_error(403, br#"{"code":"bad-credentials"}"#);
    assert!(is_unauthorized(&bad));
    let free = status_error(429, br#"{"code":"free-usage-exhausted"}"#);
    assert!(!credential_scoped(&free));
    assert_eq!(free.retry_after, Some(FREE_USAGE_COOLDOWN));
}
