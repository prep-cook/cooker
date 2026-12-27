//! Quota classification tests.

use super::*;

fn headers(values: &[(&str, &str)]) -> HeaderMap {
    values
        .iter()
        .map(|(key, value)| {
            (
                http::HeaderName::from_bytes(key.as_bytes()).unwrap(),
                value.parse().unwrap(),
            )
        })
        .collect()
}

#[test]
fn model_shared_and_fast_entitlement_scopes() {
    let mut error = ExecError::local(429, FailureScope::Credential, r#"{"error":{"message":"slow down"}}"#);
    assert_eq!(classify(error.clone(), false).scope, FailureScope::Model);
    error
        .headers
        .insert("anthropic-ratelimit-unified-5h-status", " Rejected ".parse().unwrap());
    assert_eq!(classify(error.clone(), false).scope, FailureScope::Credential);
    error.body = bytes::Bytes::from_static(br#"{"error":{"message":"Usage credits are required for fast mode"}}"#);
    assert_eq!(
        classify(error.clone(), false).scope,
        FailureScope::Credential,
        "shared window takes precedence"
    );
    error.headers.clear();
    assert_eq!(classify(error, false).scope, FailureScope::Request);
}

#[test]
fn overage_only_excludes_retry_after_and_unhealthy_missing_windows_do_not() {
    let now = UNIX_EPOCH + Duration::from_secs(1000);
    let mut h = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.0"),
        ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
        ("anthropic-ratelimit-unified-reset", "2000"),
        ("anthropic-ratelimit-unified-7d_oi-reset", "4000"),
        ("retry-after", "5000"),
    ]);
    assert!(!shared_rejection(&h));
    assert_eq!(reset(&h, now, Duration::ZERO), None);
    for utilization in ["NaN", "-0.1", "1", "inf", "bad"] {
        h.insert(
            "anthropic-ratelimit-unified-5h-utilization",
            utilization.parse().unwrap(),
        );
        assert!(shared_rejection(&h), "{utilization}");
        assert_eq!(reset(&h, now, Duration::from_secs(3)), Some(Duration::from_secs(5003)));
    }
}

#[test]
fn latest_relevant_deadline_fractional_seconds_and_dates() {
    let now = UNIX_EPOCH + Duration::from_secs(1000);
    let h = headers(&[
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-reset", "1030.5"),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("anthropic-ratelimit-unified-7d-reset", "999999"),
        ("retry-after", "20.25"),
    ]);
    assert_eq!(
        reset(&h, now, Duration::from_secs(7)),
        Some(Duration::from_millis(37500))
    );
    let date = "Fri, 02 Oct 2026 12:00:00 GMT";
    let expected = httpdate::parse_http_date(date).unwrap();
    assert_eq!(retry_after(date, now), Some(expected));
    assert_eq!(timestamp("2026-10-02T12:00:00Z"), Some(expected));
    for bad in ["NaN", "inf", "-1", "0", "1e100", "wrong"] {
        assert_eq!(retry_after(bad, now), None);
    }
}

/// The Issue6465 cases of v8.0.27's claude_ratelimit_test.go (8080967): whether the
/// shared windows rejected the credential, and the cooldown without fuzz.
#[test]
fn overage_billing_resets_and_far_deadlines_are_ignored_like_go() {
    let now = |rfc3339: &str| SystemTime::from(chrono::DateTime::parse_from_rfc3339(rfc3339).unwrap());
    let oct7 = now("2026-10-07T20:46:04Z");
    let unix = |t: SystemTime, after: u64| (t.duration_since(UNIX_EPOCH).unwrap().as_secs() + after).to_string();
    let five_hours = unix(oct7, 5 * 3600);
    let oct29 = now("2026-10-29T00:00:00Z");
    let billing = unix(oct29, 48 * 3600);
    let h = |pairs: &[(&str, &str)]| headers(pairs);
    let cases = [
        (
            "overage claim without shared windows",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-representative-claim", "overage"),
                ("anthropic-ratelimit-unified-reset", "1793491200"),
                ("anthropic-ratelimit-unified-overage-status", "allowed"),
                ("anthropic-ratelimit-unified-overage-reset", "1793491200"),
                ("anthropic-ratelimit-unified-overage-utilization", "0.11"),
            ]),
            oct7,
            false,
            None,
        ),
        (
            "rejected 5h window ignores the monthly unified reset",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-reset", &five_hours),
                ("anthropic-ratelimit-unified-reset", "1793491200"),
                ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
            ]),
            oct7,
            true,
            Some(5 * 3600),
        ),
        (
            "unified reset equal to the overage reset leaves Retry-After",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-representative-claim", "overage"),
                ("anthropic-ratelimit-unified-7d-status", "allowed"),
                ("anthropic-ratelimit-unified-7d-utilization", "0.69"),
                ("anthropic-ratelimit-unified-reset", &billing),
                ("anthropic-ratelimit-unified-overage-status", "rejected"),
                ("anthropic-ratelimit-unified-overage-reset", &billing),
                ("retry-after", "60"),
            ]),
            oct29,
            true,
            Some(60),
        ),
        (
            "five_hour claim with overage disabled stays credential-wide",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
                (
                    "anthropic-ratelimit-unified-overage-disabled-reason",
                    "org_level_disabled",
                ),
                ("retry-after", "10800"),
            ]),
            oct7,
            true,
            Some(3 * 3600),
        ),
        (
            "overage claim with exhausted 5h utilization stays credential-wide",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-representative-claim", "overage"),
                ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
                ("retry-after", "10800"),
            ]),
            oct7,
            true,
            Some(3 * 3600),
        ),
        (
            "overage claim with healthy utilization stays model-scoped",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-representative-claim", "overage"),
                ("anthropic-ratelimit-unified-5h-utilization", "0.00"),
                ("anthropic-ratelimit-unified-reset", "1793491200"),
                ("anthropic-ratelimit-unified-overage-reset", "1793491200"),
                ("retry-after", "10800"),
            ]),
            oct7,
            false,
            None,
        ),
        (
            "Retry-After beyond seven days",
            h(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                ("anthropic-ratelimit-unified-5h-status", "rejected"),
                ("retry-after", "2034192"),
            ]),
            oct7,
            true,
            None,
        ),
        (
            "allowed unified status keeps a short Retry-After",
            h(&[
                ("anthropic-ratelimit-unified-status", "allowed"),
                ("anthropic-ratelimit-unified-representative-claim", "overage"),
                ("anthropic-ratelimit-unified-overage-status", "allowed"),
                ("retry-after", "30"),
            ]),
            oct7,
            false,
            Some(30),
        ),
        (
            "missing unified status keeps a short Retry-After",
            h(&[
                ("anthropic-ratelimit-unified-representative-claim", "overage"),
                ("anthropic-ratelimit-unified-overage-status", "allowed"),
                ("retry-after", "30"),
            ]),
            oct7,
            false,
            Some(30),
        ),
    ];
    for (name, headers, now, shared, cooldown) in cases {
        assert_eq!(shared_rejection(&headers), shared, "{name}: shared rejection");
        assert_eq!(
            reset(&headers, now, Duration::ZERO),
            cooldown.map(Duration::from_secs),
            "{name}: cooldown"
        );
    }
}

/// TestQuotaStateObserveResponseHeadersRetainsMeasuredClaudeAndCodexWatermarks (the
/// Claude half), quota_signals_test.go.
#[test]
fn claude_observation_keeps_go_measured_watermarks() {
    let measured = [
        ("Anthropic-Ratelimit-Unified-5h-Status", "allowed"),
        ("Anthropic-Ratelimit-Unified-5h-Utilization", "0.0"),
        ("Anthropic-Ratelimit-Unified-5h-Reset", "1787296800"),
        ("Anthropic-Ratelimit-Unified-7d-Status", "allowed"),
        ("Anthropic-Ratelimit-Unified-7d-Utilization", "0.53"),
        ("Anthropic-Ratelimit-Unified-7d-Reset", "1787695200"),
        ("Anthropic-Ratelimit-Unified-Fallback-Percentage", "0.5"),
        (
            "Anthropic-Ratelimit-Unified-Overage-Disabled-Reason",
            "member_zero_credit_limit",
        ),
        ("Anthropic-Ratelimit-Unified-Overage-Status", "rejected"),
        ("Anthropic-Ratelimit-Unified-Representative-Claim", "five_hour"),
        ("Anthropic-Ratelimit-Unified-Reset", "1787296800"),
        ("Anthropic-Ratelimit-Unified-Status", "allowed"),
    ];
    let mut all = measured.to_vec();
    all.push(("Anthropic-Workspace-Id", "workspace-must-not-be-quota-signal"));
    // Codex's signals are not Claude's (TestQuotaStateObserveResponseHeadersKeepsProviderScopedSignals).
    all.push(("X-Codex-Primary-Used-Percent", "2"));
    all.push(("Authorization", "Bearer secret"));
    let signals = claude_signals(&headers(&all));
    let want: std::collections::BTreeMap<String, String> = measured
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    assert_eq!(signals, want);
}

/// TestObserveResponseHeadersReplacesStaleWatermarks,
/// ...KeepsSnapshotWhenResponseCarriesNoSignal, ...AdvancesObservedAtOnRepeatedValues
/// and ...RejectsControlCharacterValues, for Claude's headers; per model as in
/// TestMarkResultQuotaFailureDoesNotEraseSiblingObservation.
#[test]
fn observations_replace_keep_advance_and_reject_like_go() {
    let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
    let account = |id: &str| AccountId::of(&crate::credential::Credential::relay_session(id));
    let (obs, c) = (Observations::default(), account("c"));
    obs.observe_at(
        &c,
        "claude-a(high)",
        &headers(&[
            ("Retry-After", "120"),
            ("Anthropic-Ratelimit-Unified-Status", "rejected"),
        ]),
        at(100),
    );
    assert_eq!(obs.snapshot(&c).unwrap().signals["Retry-After"], "120");
    obs.observe_at(
        &c,
        "claude-b",
        &headers(&[("Anthropic-Ratelimit-Unified-Status", "allowed")]),
        at(200),
    );
    let snap = obs.snapshot(&c).unwrap();
    assert!(
        !snap.signals.contains_key("Retry-After"),
        "a stale Retry-After never survives"
    );
    assert_eq!(snap.signals["Anthropic-Ratelimit-Unified-Status"], "allowed");
    assert_eq!(snap.observed_at, at(200));
    // Each model keeps its own latest snapshot, keyed without the thinking suffix:
    // a response for one model never replaces a sibling's.
    let models = obs.model_snapshots(&c);
    assert_eq!(models.keys().collect::<Vec<_>>(), ["claude-a", "claude-b"]);
    assert_eq!(models["claude-a"].signals["Retry-After"], "120");
    assert_eq!(models["claude-a"].observed_at, at(100));
    assert_eq!(
        models["claude-b"].signals["Anthropic-Ratelimit-Unified-Status"],
        "allowed"
    );
    // No signal: the previous snapshots stay.
    obs.observe_at(
        &c,
        "claude-b",
        &headers(&[("Content-Type", "application/json")]),
        at(300),
    );
    assert_eq!(obs.snapshot(&c).unwrap().observed_at, at(200));
    assert_eq!(obs.model_snapshots(&c)["claude-b"].observed_at, at(200));
    // Repeated values still advance the observation time.
    obs.observe_at(
        &c,
        "claude-b",
        &headers(&[("Anthropic-Ratelimit-Unified-Status", "allowed")]),
        at(400),
    );
    assert_eq!(obs.snapshot(&c).unwrap().observed_at, at(400));
    // Control characters, empty and oversized values are never stored.
    let mut bad = headers(&[("Anthropic-Ratelimit-Unified-Status", "")]);
    bad.insert(
        "anthropic-ratelimit-unified-reset",
        // The only control byte an HTTP header value can carry.
        http::HeaderValue::from_bytes(b"1\tX-Injected: 1").unwrap(),
    );
    bad.insert("anthropic-ratelimit-unified-claim", "x".repeat(513).parse().unwrap());
    assert!(claude_signals(&bad).is_empty());
    assert!(obs.snapshot(&account("other")).is_none());
}

/// TestObserveResponseHeadersTruncatesDeterministically, for Claude: the first 64 names.
#[test]
fn claude_signals_cap_at_64_by_name() {
    let many: Vec<(String, String)> = (0..128)
        .map(|i| (format!("Anthropic-Ratelimit-Unified-L{i:03}-Status"), i.to_string()))
        .collect();
    let refs: Vec<(&str, &str)> = many.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let signals = claude_signals(&headers(&refs));
    assert_eq!(signals.len(), 64);
    assert!(signals.contains_key("Anthropic-Ratelimit-Unified-L000-Status"));
    assert!(signals.contains_key("Anthropic-Ratelimit-Unified-L063-Status"));
    assert!(!signals.contains_key("Anthropic-Ratelimit-Unified-L064-Status"));
}

#[test]
fn a_fable_weekly_rejection_without_5h_headers_is_model_scoped() {
    let mut h = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-representative-claim", "overage"),
        ("anthropic-ratelimit-unified-7d-status", "allowed"),
        ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
    ]);
    assert!(!shared_rejection(&h));
    for unreadable in ["n/a", ""] {
        h.insert(
            "anthropic-ratelimit-unified-5h-utilization",
            unreadable.parse().unwrap(),
        );
        assert!(
            shared_rejection(&h),
            "an unreadable 5h utilization is not an absent one"
        );
    }
}
