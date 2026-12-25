use super::*;

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    pairs
        .iter()
        .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
        .collect()
}

fn user_id() -> String {
    let identity = format!(
        r#"{{"device_id":"{}","account_uuid":"","session_id":"{SESSION}"}}"#,
        "a".repeat(64)
    );
    serde_json::to_string(&identity).unwrap()
}

/// A Haiku session-title helper in the measured Title280 shape.
fn helper(user_agent: &str, package: &str, runtime: &str) -> (HeaderMap, String) {
    let betas = helper_betas(
        true,
        &[
            "structured-outputs-2025-12-15",
            "server-side-fallback-2026-06-01",
            "fallback-credit-2026-06-01",
            "cache-diagnosis-2026-04-07",
        ],
    );
    let mut pairs = vec![
        ("user-agent", user_agent),
        ("x-app", "cli"),
        ("accept", "application/json"),
        ("content-type", "application/json"),
        ("x-stainless-lang", "js"),
        ("x-stainless-runtime", "node"),
        ("x-stainless-retry-count", "0"),
        ("x-stainless-timeout", "600"),
        ("x-stainless-os", "MacOS"),
        ("x-stainless-arch", "arm64"),
        ("anthropic-version", "2023-06-01"),
        ("anthropic-dangerous-direct-browser-access", "true"),
        ("accept-encoding", "gzip, deflate, br, zstd"),
        ("anthropic-beta", betas.as_str()),
        ("x-claude-code-session-id", SESSION),
    ];
    if !package.is_empty() {
        pairs.push(("x-stainless-package-version", package));
    }
    if !runtime.is_empty() {
        pairs.push(("x-stainless-runtime-version", runtime));
    }
    let body = format!(
        r#"{{"model":"{HELPER_MODEL}","max_tokens":80,"messages":[{{"role":"user","content":"title"}}],"metadata":{{"user_id":{}}},"output_config":{{"format":{{"type":"json_schema","schema":{{"type":"object"}}}}}}}}"#,
        user_id()
    );
    (headers(&pairs), body)
}

/// A newer release's helper is confirmed with its own versions while its measured
/// shape holds, like its main requests; without valid versions it is cloaked.
#[test]
fn newer_release_helpers_follow_the_main_requests() {
    let s = Settings::default();
    let confirmed = |ua: &str, package: &str, runtime: &str| {
        let (h, body) = helper(ua, package, runtime);
        let d = detect(&h, &body, false, &s);
        d.confirmed && d.helper_profile
    };
    assert!(
        confirmed("claude-cli/2.1.280 (external, cli)", "0.112.1", "v26.3.0"),
        "baseline"
    );
    assert!(confirmed("claude-cli/2.2.3 (external, cli)", "0.120.4", "v27.0.1"));
    assert!(!confirmed("claude-cli/2.2.3 (external, cli)", "", "v27.0.1"));
    assert!(!confirmed("claude-cli/2.2.3 (external, cli)", "0.120", "v27.0.1"));
    // The baseline release still needs the exact baseline tuple (Go).
    assert!(!confirmed("claude-cli/2.1.280 (external, cli)", "0.120.4", "v27.0.1"));
    // A changed shape falls back to cloaking.
    let (h, body) = helper("claude-cli/2.2.3 (external, cli)", "0.120.4", "v27.0.1");
    let body = body.replace(r#""max_tokens":80"#, r#""max_tokens":81"#);
    assert!(!detect(&h, &body, false, &s).confirmed);
}

/// A standard request from a newer release is confirmed only with both Stainless
/// version headers well formed; the baseline release does not need them.
#[test]
fn newer_release_needs_valid_stainless_versions() {
    let s = Settings::default();
    let body = format!(
        r#"{{"model":"claude-sonnet-4-6","metadata":{{"user_id":{}}},"messages":[]}}"#,
        user_id()
    );
    let confirmed = |ua: &str, versions: &[(&str, &str)]| {
        let mut pairs = vec![
            ("user-agent", ua),
            ("x-app", "cli"),
            ("anthropic-beta", "claude-code-20250219"),
        ];
        pairs.extend_from_slice(versions);
        detect(&headers(&pairs), &body, false, &s).confirmed
    };
    let valid = [
        ("x-stainless-package-version", "0.120.4"),
        ("x-stainless-runtime-version", "v27.0.1"),
    ];
    assert!(confirmed("claude-cli/2.2.3 (external, cli)", &valid));
    assert!(!confirmed("claude-cli/2.2.3 (external, cli)", &valid[..1]));
    assert!(!confirmed(
        "claude-cli/2.2.3 (external, cli)",
        &[
            ("x-stainless-package-version", "0.120.4"),
            ("x-stainless-runtime-version", "27.0.1")
        ]
    ));
    assert!(confirmed("claude-cli/2.1.280 (external, cli)", &[]));
    // Forwarding reads each header's first value: an empty first value with a valid
    // second one would send the baseline SDK version under the 2.2.3 User-Agent.
    let mut h = headers(&[
        ("user-agent", "claude-cli/2.2.3 (external, cli)"),
        ("x-app", "cli"),
        ("anthropic-beta", "claude-code-20250219"),
        ("x-stainless-runtime-version", "v27.0.1"),
    ]);
    h.append("x-stainless-package-version", "".parse().unwrap());
    h.append("x-stainless-package-version", "0.120.4".parse().unwrap());
    assert!(!detect(&h, &body, false, &s).confirmed);
}

/// With a stabilized profile nothing newer is forwarded, so Go's rules apply: a
/// 2.1.290 request is Claude Code without Stainless headers, and its helper is
/// confirmed only with the exact baseline tuple.
#[test]
fn stabilized_profiles_keep_go_detection() {
    let mut s = Settings::default();
    s.header_defaults.stabilize_device_profile = true;
    let body = format!(
        r#"{{"model":"claude-sonnet-4-6","metadata":{{"user_id":{}}},"messages":[]}}"#,
        user_id()
    );
    let h = headers(&[
        ("user-agent", "claude-cli/2.1.290 (external, cli)"),
        ("x-app", "cli"),
        ("anthropic-beta", "claude-code-20250219"),
    ]);
    assert!(detect(&h, &body, false, &s).confirmed);
    assert!(detect(&h, &body, true, &s).confirmed, "count_tokens");
    let (h, body) = helper("claude-cli/2.1.290 (external, cli)", "0.120.4", "v27.0.1");
    assert!(!detect(&h, &body, false, &s).confirmed);
}
