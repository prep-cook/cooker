use super::*;
use bytes::Bytes;

/// The Claude and Antigravity compaction summary failures (Go `fmt.Errorf`, v8.0.35
/// 2bc236d2): a normal model failure on the trigger path, availability-neutral on the
/// compact alt, and never a retry round.
#[test]
fn compaction_summary_failures_follow_go() {
    for message in [
        "extract summary: no summary text found in upstream response",
        "seal compaction capsule: generate nonce: x",
    ] {
        let e = ExecError::local(0, FailureScope::Model, message);
        assert!(!skips_cooldown(&e), "{message}");
        assert!(!is_retry_round(&e), "{message}");
        assert!(!is_transport(&e), "{message}");
        assert_eq!(compact_class(&e), CompactClass::Transient, "{message}");
        assert!(!is_request_invalid(&e), "{message}");
    }
}

/// Go 56eee6a4 (TestManager_MarkResult_ConnectionLifecycleDoesNotCooldown and the
/// shouldRetryAfterError table): a statusless HTTP/2 closed-connection error, bare or
/// wrapped as a `url.Error`, is a connection drop: no cooldown, and a retry round.
#[test]
fn http2_closed_connections_are_transient_like_go() {
    for message in [
        "http2: client connection force closed via ClientConn.Close",
        "http2: client conn is closed",
        "Post \"https://example.com\": http2: client conn is closed",
    ] {
        let e = ExecError::local(0, FailureScope::Model, message);
        assert!(skips_cooldown(&e), "{message}");
        assert!(is_retry_round(&e), "{message}");
    }
    let other = ExecError::local(0, FailureScope::Model, "http2: server sent GOAWAY");
    assert!(!skips_cooldown(&other) && !is_retry_round(&other));
}

fn upstream(status: u16, body: &str) -> ExecError {
    let mut e = ExecError::local(status, FailureScope::Request, body.to_owned());
    e.headers.insert("content-type", "application/json".parse().unwrap());
    e
}

#[test]
fn request_faults_follow_go_status_and_body_rules() {
    // Anthropic's invalid_request_error envelope is a request fault even on 500.
    assert!(is_request_invalid(&upstream(
        500,
        r#"{"type":"error","error":{"type":"invalid_request_error"}}"#
    )));
    // 429/402 stay credential failures whatever the body says.
    assert!(!is_request_invalid(&upstream(
        429,
        r#"{"error":{"type":"invalid_request_error"}}"#
    )));
    // 401 authentication_error is a credential failure.
    assert!(!is_request_invalid(&upstream(
        401,
        r#"{"error":{"type":"authentication_error"}}"#
    )));
    // An upstream 404 marked Request by the executor is not a request fault in Go.
    assert!(!is_request_invalid(&upstream(404, "not found")));
    // Except Claude's missing thread state (v8.0.27 TestIsRequestFault cases): only
    // the client can recover, by replaying the conversation.
    const THREAD: &str = "No thread state was found for the requested previous_message_id. Replay the full conversation with thread create to start a new Thread.";
    let json = format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}"}}}}"#);
    assert!(is_request_invalid(&upstream(404, &json)));
    assert!(is_request_invalid(&upstream(404, THREAD)));
    assert!(!is_request_invalid(&upstream(
        404,
        r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#
    )));
    assert!(!is_request_fault(500, &json));
    assert!(is_request_invalid(&upstream(422, "bad")));
    // Model-not-found is a capability mismatch, even on 400.
    assert!(!is_request_invalid(&upstream(
        400,
        r#"{"error":{"code":"model_not_found"}}"#
    )));
    assert!(!is_request_invalid(&upstream(400, "invalid_grant")));
    // A local Request error (no upstream headers) is explicit.
    assert!(is_request_invalid(&ExecError::local(
        501,
        FailureScope::Request,
        "not supported"
    )));
    let transport = ExecError::local(502, FailureScope::Transport, "reset");
    assert!(!is_request_invalid(&transport) && is_retry_round(&transport));
    assert_eq!(response_status(&transport), 500);
}

#[test]
fn special_classifiers_match_go() {
    assert!(is_model_support(404, "The model is not supported for this account"));
    assert!(!is_model_support(500, "model not supported"));
    assert!(!is_model_support(
        500,
        r#"{"error":{"type":"not_found_error","message":"model: claude-x"}}"#
    ));
    assert!(explicit_model_not_found(
        r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-x"}}"#,
        "claude-x"
    ));
    assert!(explicit_model_not_found(
        r#"{"error":{"message":"The model `gpt-9` does not exist"}}"#,
        "gpt-9"
    ));
    assert!(!explicit_model_not_found(
        r#"{"error":{"message":"model field missing in request body"}}"#,
        ""
    ));
    assert!(is_invalid_grant(400, r#"{"error":"invalid_grant"}"#));
    assert!(!is_invalid_grant(403, "invalid_grant"));
    assert!(is_refused_grant(401, "status 400: invalid_grant") && is_refused_grant(401, "refresh_token_reused"));
    assert!(!is_refused_grant(502, "status 500: refresh_token_reused"));
    assert!(is_cloudflare(403, "<title>Just a moment...</title> cloudflare"));
    assert!(!is_cloudflare(503, "challenge-platform"));
    let count_404 = upstream(404, "Not Found");
    assert!(is_count_endpoint_missing(&count_404, "claude-x(high)"));
    assert!(!is_count_endpoint_missing(
        &upstream(404, r#"{"error":{"code":"model_not_found"}}"#),
        "claude-x"
    ));
    let mut empty = upstream(500, "");
    empty.body = Bytes::new();
    assert_eq!(error_text(&empty), "status 500");
}

/// The first matching row decides how dispatch treats a failed compact.
#[test]
fn a_compact_failure_falls_in_the_first_matching_class() {
    for (error, class) in [
        (upstream(401, "no"), CompactClass::Credential),
        (upstream(402, "pay"), CompactClass::Credential),
        (upstream(403, "no"), CompactClass::Credential),
        (upstream(429, "quota"), CompactClass::Credential),
        (upstream(400, "invalid_grant"), CompactClass::Credential),
        (
            upstream(403, "<title>Just a moment...</title> cloudflare"),
            CompactClass::Credential,
        ),
        (upstream(404, "nope"), CompactClass::Unsupported),
        (upstream(405, "nope"), CompactClass::Unsupported),
        // Before the generic 5xx bucket, and before a request-fault body.
        (upstream(501, "not implemented"), CompactClass::Unsupported),
        (
            upstream(404, r#"{"error":{"type":"invalid_request_error"}}"#),
            CompactClass::Unsupported,
        ),
        (upstream(400, "bad"), CompactClass::ClientFault),
        (upstream(409, "bad"), CompactClass::ClientFault),
        (upstream(413, "bad"), CompactClass::ClientFault),
        (upstream(422, "bad"), CompactClass::ClientFault),
        (
            upstream(500, r#"{"error":{"code":"context_length_exceeded"}}"#),
            CompactClass::ClientFault,
        ),
        (upstream(408, "slow"), CompactClass::Transient),
        (upstream(500, "boom"), CompactClass::Transient),
        (upstream(502, "boom"), CompactClass::Transient),
        (upstream(503, "boom"), CompactClass::Transient),
        (upstream(504, "boom"), CompactClass::Transient),
        (upstream(599, "boom"), CompactClass::Transient),
        (
            ExecError::local(502, FailureScope::Transport, "reset"),
            CompactClass::Transient,
        ),
    ] {
        assert_eq!(compact_class(&error), class, "{error:?}");
    }
}

#[test]
fn only_anthropics_exact_credit_balance_refusal_is_the_keys_fault() {
    let body =
        |kind: &str, message: &str| format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"{message}"}}}}"#);
    let empty = body(
        "invalid_request_error",
        "Your credit balance is too low to access the Anthropic API.",
    );
    assert!(!is_request_invalid(&upstream(400, &empty)));
    assert_eq!(compact_class(&upstream(400, &empty)), CompactClass::Credential);
    for other in [
        body(
            "invalid_request_error",
            "messages: Your credit balance is too low is not a role",
        ),
        body(
            "permission_error",
            "Your credit balance is too low to access the Anthropic API.",
        ),
    ] {
        assert!(is_request_invalid(&upstream(400, &other)), "{other}");
    }
    assert!(is_request_fault(422, &empty));
}

#[test]
fn only_the_plain_cloudflare_1010_refusal_cools_nothing() {
    let blocked = upstream(403, "error code: 1010\n");
    assert!(skips_cooldown(&blocked));
    assert!(!is_retry_round(&blocked));
    assert!(!is_request_invalid(&blocked), "another credential is still tried");
    for (status, body) in [
        (403, "error code: 10100"),
        (403, "error code: 1020"),
        (403, r#"{"error":{"message":"error code: 1010"}}"#),
        (401, "error code: 1010"),
    ] {
        assert!(!skips_cooldown(&upstream(status, body)), "{status} {body}");
    }
}

#[test]
fn a_bare_count_404_405_or_501_is_a_missing_endpoint() {
    for status in [404, 405, 501] {
        assert!(
            is_count_endpoint_missing(&upstream(status, "nope"), "some-model"),
            "{status}"
        );
        assert!(!is_count_endpoint_missing(
            &upstream(status, r#"{"error":{"code":"model_not_found"}}"#),
            "some-model"
        ));
    }
    assert!(!is_count_endpoint_missing(&upstream(500, "nope"), "some-model"));
    let challenge = upstream(405, "<script src=\"/cdn-cgi/challenge-platform/x\"></script>");
    assert!(!is_count_endpoint_missing(&challenge, "some-model"));
}

/// Upstreams quote what the client sent in the text of a refusal, and validators send its JSON
/// back; neither says anything about the credential.
#[test]
fn a_refusal_that_repeats_the_clients_words_stays_the_requests_fault() {
    for words in [
        "invalid_grant",
        "model is not supported",
        "The 'gpt-x' model is not supported when using Codex with a ChatGPT account.",
        "The requested model is not supported",
        "model_not_found",
        "unknown_model",
        "just a moment cloudflare",
        "/cdn-cgi/challenge-platform/",
        "status 401: 401 unauthorized",
    ] {
        for (status, body) in [
            (
                400,
                format!(r#"{{"error":{{"type":"invalid_request_error","message":"Unknown parameter: '{words}'."}}}}"#),
            ),
            (400, format!(r#"{{"detail":"Unsupported value: {words}"}}"#)),
            (
                422,
                format!(
                    r#"{{"detail":[{{"type":"missing","msg":"Field required","input":{{"code":"{words}","type":"{words}","message":"{words}"}}}}]}}"#
                ),
            ),
            (400, format!("unknown tool {words}")),
            (400, format!("<html><body>&lt;title&gt;{words}</body></html>")),
        ] {
            let e = upstream(status, &body);
            assert!(is_request_invalid(&e) && skips_cooldown(&e), "{body}");
            assert!(!is_unauthorized(&e), "{body}");
        }
    }
    // The model's name is the only free part of the sentence.
    for message in [
        "The 'x' tool of the 'gpt-x' model is not supported when using Codex with a ChatGPT account.",
        "The '' model is not supported when using Codex with a ChatGPT account.",
    ] {
        let e = upstream(400, &format!(r#"{{"detail":"{message}"}}"#));
        assert!(is_request_invalid(&e), "{message}");
    }
    let field = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low: Extra inputs are not permitted"}}"#;
    assert!(is_request_invalid(&upstream(400, field)));
}

#[test]
fn a_code_or_a_whole_message_still_names_the_credentials_fault() {
    for body in [
        r#"{"error":"invalid_grant","error_description":"Bad Request"}"#,
        r#"{"error":{"type":"invalid_grant","message":"x"}}"#,
        "token refresh failed with status 400: invalid_grant",
        r#"{"error":{"code":"model_not_supported","message":"x"}}"#,
        r#"{"error":{"message":"The requested model is not supported."}}"#,
        r#"{"detail":"The 'gpt-x' model is not supported when using Codex with a ChatGPT account."}"#,
        r#"{"error":{"type":"invalid_request_error","message":"The 'gpt-x' model is not supported when using Codex with a ChatGPT account."}}"#,
        r#"[{"error":{"code":"model_not_found"}}]"#,
        r#"{"response":{"error":{"type":"model_not_found"}}}"#,
        "<html><script src=\"/cdn-cgi/challenge-platform/x\"></script></html>",
    ] {
        let e = upstream(400, body);
        assert!(!is_request_invalid(&e) && !skips_cooldown(&e), "{body}");
    }
    assert!(is_unauthorized(&upstream(401, "no")));
}
