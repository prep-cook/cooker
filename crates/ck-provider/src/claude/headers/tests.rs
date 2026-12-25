use super::*;

#[test]
fn canonical_matches_go() {
    assert_eq!(canonical("x-stainless-os"), "X-Stainless-Os");
    assert_eq!(canonical("anthropic-BETA"), "Anthropic-Beta");
    assert_eq!(canonical("bad header"), "bad header");
    assert_eq!(canonical("x_y"), "X_y");
}

#[test]
fn passthrough_skips_the_cached_session_like_go() {
    // Neither fingerprinted nor confirmed: the builder returns before it reads
    // the cached session, so the caller must not look it up.
    assert!(!needs_cached_session(false, false, ""));
    assert!(needs_cached_session(true, false, ""));
    assert!(needs_cached_session(false, true, " "));
    assert!(!needs_cached_session(true, true, "explicit-session"));
}

#[test]
fn custom_beta_keeps_required_thinking_binding() {
    let settings = Settings::default();
    let incoming = HeaderMap::new();
    let attributes = [("header:anthropic-beta".into(), "claude-code-20250219".into())].into();
    let h = build(&Plan {
        api_key: "sk-ant-api03-FAKE",
        bearer: true,
        first_party: false,
        count_tokens: false,
        stream: true,
        extra_betas: &[],
        body: r#"{"model":"claude-opus-5-5","thinking":{"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}}}"#,
        incoming: &incoming,
        confirmed: false,
        helper: false,
        cli_fingerprint: true,
        use_oauth_betas: false,
        session_id: "",
        settings: &settings,
        attributes: &attributes,
        cpa_session: "",
        device_profile: None,
        cached_session_id: "",
        official: false,
    });
    assert_eq!(
        h.get("Anthropic-Beta"),
        "claude-code-20250219,thinking-binding-controls-2026-08-01"
    );

    let incoming: HeaderMap = [("anthropic-beta", "claude-code-20250219")]
        .into_iter()
        .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
        .collect();
    let h = build(&Plan {
        api_key: "sk-ant-oat01-FAKE",
        bearer: true,
        first_party: true,
        count_tokens: false,
        stream: false,
        extra_betas: &[],
        body: r#"{"model":"claude-opus-5-5","thinking":{"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}}}"#,
        incoming: &incoming,
        confirmed: true,
        helper: false,
        cli_fingerprint: true,
        use_oauth_betas: false,
        session_id: "",
        settings: &settings,
        attributes: &Default::default(),
        cpa_session: "",
        device_profile: None,
        cached_session_id: "",
        official: false,
    });
    assert_eq!(
        h.get("Anthropic-Beta"),
        "claude-code-20250219,thinking-binding-controls-2026-08-01"
    );
}

#[test]
fn fingerprinted_credentials_keep_their_wire_headers() {
    let settings = Settings::default();
    let request_id = "9b6a3f8e-1c2d-4e5f-8a9b-0c1d2e3f4a5b";
    let session_id = "dd01238e-cdb5-5572-8f27-a28d98fe9075";
    let incoming: HeaderMap = [
        ("authorization", "Bearer fixture-client-key"),
        ("content-type", "application/json"),
        ("anthropic-version", "2023-06-01"),
        ("user-agent", "claude-cli/2.1.280 (external, cli)"),
        ("x-stainless-os", "MacOS"),
        ("x-stainless-arch", "arm64"),
        ("x-client-request-id", request_id),
        ("x-claude-code-session-id", "11111111-2222-4333-8444-555555555555"),
    ]
    .into_iter()
    .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
    .collect();
    let attributes = Default::default();
    let body = r#"{"model":"claude-sonnet-4-6","diagnostics":{"previous_message_id":null}}"#;
    let common_betas = concat!(
        "interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,",
        "thinking-token-count-2026-05-13,context-management-2025-06-27,",
        "prompt-caching-scope-2026-01-05,effort-2025-11-24,"
    );
    let oauth_betas = format!(
        "claude-code-20250219,oauth-2025-04-20,{common_betas}extended-cache-ttl-2025-04-11,cache-diagnosis-2026-04-07"
    );
    let api_key_betas = format!("claude-code-20250219,{common_betas}cache-diagnosis-2026-04-07");
    for (name, api_key, bearer, cli_fingerprint, confirmed, expected_betas) in [
        ("OAuth cloak", "sk-ant-oat01-FAKE", true, true, false, &oauth_betas),
        ("API-key cloak", "sk-ant-api03-FAKE", false, true, false, &api_key_betas),
        ("OAuth native", "sk-ant-oat01-FAKE", true, false, true, &oauth_betas),
        (
            "API-key native",
            "sk-ant-api03-FAKE",
            false,
            false,
            true,
            &api_key_betas,
        ),
    ] {
        let h = build(&Plan {
            api_key,
            bearer,
            first_party: true,
            count_tokens: false,
            stream: false,
            extra_betas: &[],
            body,
            incoming: &incoming,
            confirmed,
            helper: false,
            cli_fingerprint,
            use_oauth_betas: bearer,
            session_id,
            settings: &settings,
            attributes: &attributes,
            cpa_session: "",
            device_profile: None,
            cached_session_id: "",
            official: false,
        });
        let (mut pairs, order) = wire(h, true, false);
        // Unconfirmed callers get a fresh UUID; all other header bytes are fixed.
        if !confirmed {
            let id = &mut pairs.iter_mut().find(|(k, _)| k == "x-client-request-id").unwrap().1;
            assert_eq!(
                uuid::Uuid::parse_str(id).unwrap().get_version_num(),
                4,
                "{name}: request ID"
            );
            *id = request_id.into();
        }
        let mut expected = vec![
            ("Accept", "application/json"),
            ("Content-Type", "application/json"),
            ("User-Agent", "claude-cli/2.1.280 (external, cli)"),
            ("X-Claude-Code-Session-Id", session_id),
            ("X-Stainless-Arch", "arm64"),
            ("X-Stainless-Lang", "js"),
            ("X-Stainless-OS", "MacOS"),
            ("X-Stainless-Package-Version", "0.112.1"),
            ("X-Stainless-Retry-Count", "0"),
            ("X-Stainless-Runtime", "node"),
            ("X-Stainless-Runtime-Version", "v26.3.0"),
            ("X-Stainless-Timeout", "600"),
            ("anthropic-beta", expected_betas.as_str()),
            ("anthropic-dangerous-direct-browser-access", "true"),
            ("anthropic-version", "2023-06-01"),
            ("x-app", "cli"),
            ("x-client-request-id", request_id),
            ("Connection", "keep-alive"),
            ("Accept-Encoding", "gzip, deflate, br, zstd"),
        ];
        if bearer {
            expected.insert(1, ("Authorization", "Bearer sk-ant-oat01-FAKE"));
        } else {
            expected.push(("X-Api-Key", "sk-ant-api03-FAKE"));
        }
        let expected_pairs: Vec<_> = expected.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        assert_eq!(pairs, expected_pairs, "{name}: header bytes and casing");
        let mut expected_order: Vec<_> = expected.iter().map(|(k, _)| *k).collect();
        let encoding = expected_order.iter().position(|k| *k == "Accept-Encoding").unwrap();
        expected_order.insert(encoding, "Host");
        expected_order.insert(encoding + 2, "Content-Length");
        assert_eq!(order, expected_order, "{name}: wire order");
    }
}
