//! What a Codex error does to the account: which failures are the account's, the model's or
//! the request's own.

use super::*;

const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"completed","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hi","annotations":[]}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#;

fn sse(event: &str) -> Reply {
    Reply::Sse {
        events: vec![event.to_owned()],
        hold_before: None,
        truncate: false,
    }
}

fn codex(mock: &Mock, keys: &[&str]) -> Service {
    let keys: String = keys.iter().map(|key| format!("      - api-key: {key}\n")).collect();
    serve(
        &format!(
            "routing:\n  strategy: fill-first\napi-keys:\n  codex:\n  - name: codex-1\n    base-url: {}\n    models:\n      - name: gpt-5.5\n      - name: gpt-5.4\n    keys:\n{keys}",
            mock.base_url()
        ),
        100_000,
    )
}

fn respond(service: &Service, model: &str) -> Response {
    let body = json!({"model":model,"input":"hi"}).to_string();
    http::post_to(service.port, "/v1/responses", Some(CLIENT_KEY), &[], &body)
}

fn wait_of(reply: &Response) -> u64 {
    assert_eq!(reply.status, 429, "{}", reply.body);
    let wait = http::header(&reply.head, "retry-after").expect("retry-after");
    wait.parse().unwrap()
}

#[test]
fn a_codex_policy_refusal_is_the_requests_fault() {
    for code in [
        "bio_policy",
        "cyber_policy_violation",
        "misalignment_policy_violation",
        "content_policy_violation",
        "image_content_policy_violation",
    ] {
        let error = json!({"code":code,"message":"refused","headers":{"Authorization":"Bearer fixture"}});
        let failed = json!({"type":"response.failed","response":{"status":"failed","error":error}});
        let answered = json!({"error":{"code":code,"message":"refused"}});
        let unauthorized = json!({"type":"error","error":{"status":401,"code":code,"message":"refused"}});
        for refusal in [
            Reply::Json(403, answered.to_string()),
            Reply::Json(401, answered.to_string()),
            sse(&failed.to_string()),
            sse(&unauthorized.to_string()),
        ] {
            let mock = Mock::start(vec![refusal, sse(COMPLETED)]);
            let service = codex(&mock, &["sk-fixture-1", "sk-fixture-2"]);
            let refused = respond(&service, "gpt-5.5");
            assert_eq!(refused.status, 400, "{code}: {}", refused.body);
            assert!(!refused.body.contains("Bearer"), "{code}: {}", refused.body);
            assert_eq!(mock.seen().len(), 1, "{code}: no failover");
            let next = respond(&service, "gpt-5.5");
            assert_eq!(next.status, 200, "{code}: {}", next.body);
            let seen = mock.seen();
            assert_eq!(seen[1].auth, seen[0].auth, "{code}: the key was not cooled");
        }
    }
}

#[test]
fn a_codex_error_answers_headers_stay_out_of_the_body() {
    let error = json!({"code":"bio_policy","message":"refused","headers":{"Authorization":"Bearer fixture"}});
    for answered in [json!({"error":error}), error.clone(), json!({"body":{"error":error}})] {
        let mock = Mock::start(vec![Reply::Json(403, answered.to_string())]);
        let refused = respond(&codex(&mock, &["sk-fixture-1"]), "gpt-5.5");
        assert_eq!(refused.status, 400, "{answered}: {}", refused.body);
        assert!(!refused.body.contains("Bearer"), "{answered}: {}", refused.body);
    }
}

#[test]
fn an_exhausted_codex_account_cools_every_model_until_its_reset() {
    let failed = |code: &str| {
        let error = json!({"code":code,"message":"used up","resets_in_seconds":3600});
        sse(&json!({"type":"response.failed","response":{"status":"failed","error":error}}).to_string())
    };
    let top_level = json!({"type":"error","code":"subscription_sharing_usage_limit_exceeded","resets_in_seconds":3600});
    let wrapped = json!({"body":{"error":{"code":"insufficient_quota","resets_in_seconds":3600}}});
    let event = json!({"type":"error","body":wrapped["body"]});
    for (name, spent) in [
        ("subscription", failed("subscription_sharing_usage_limit_exceeded")),
        ("quota", failed("insufficient_quota")),
        ("credit", failed("credit_balance_exhausted")),
        ("top-level event", sse(&top_level.to_string())),
        ("body.error answer", Reply::Json(429, wrapped.to_string())),
        ("body.error event", sse(&event.to_string())),
    ] {
        let mock = Mock::start(vec![spent, sse(COMPLETED)]);
        let service = codex(&mock, &["sk-fixture-1"]);
        let first = respond(&service, "gpt-5.5");
        assert_eq!(first.status, 429, "{name}: {}", first.body);
        let wait = wait_of(&respond(&service, "gpt-5.4"));
        assert!((3500..=3600).contains(&wait), "{name}: {wait}");
        assert_eq!(mock.seen().len(), 1, "{name}: the account is not asked again");
    }
}

#[test]
fn a_codex_turn_rate_limit_cools_the_model_for_its_retry_after() {
    let limited = json!({"type":"error","error":{"code":"turn_rate_limit_exceeded","type":"rate_limit_error","message":"slow down","headers":{"Retry-After":"120"}}});
    let mock = Mock::start(vec![sse(&limited.to_string()), sse(COMPLETED)]);
    let service = codex(&mock, &["sk-fixture-1"]);
    let first = respond(&service, "gpt-5.5");
    assert_eq!(first.status, 429, "{}", first.body);
    let other = respond(&service, "gpt-5.4");
    assert_eq!(other.status, 200, "{}", other.body);
    let wait = wait_of(&respond(&service, "gpt-5.5"));
    assert!((100..=120).contains(&wait), "{wait}");
    assert_eq!(mock.seen().len(), 2);
}
