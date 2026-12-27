//! Session affinity and policy changes.

use super::*;

#[test]
fn affinity_beats_recovered_priority_until_unusable_or_expired() {
    let low = cred("a", serde_json::json!({"priority":-1}));
    let high = cred("b", serde_json::json!({"priority":9}));
    let p = Policy {
        strategy: Strategy::FillFirst,
        session_affinity: true,
        session_affinity_ttl: Duration::from_secs(10),
        ..Default::default()
    };
    let sel = Selection {
        session: Some("session".into()),
        ..selection("m")
    };
    let now = Instant::now();
    let mut s = Scheduler::default();
    assert_eq!(s.pick(&tag(&[&low]), &sel, &p, now).unwrap().id, "a");
    assert_eq!(
        s.pick(&tag(&[&low, &high]), &sel, &p, now + Duration::from_secs(5))
            .unwrap()
            .id,
        "a"
    );
    assert_eq!(
        s.pick(&tag(&[&low, &high]), &sel, &p, now + Duration::from_secs(15))
            .unwrap()
            .id,
        "b"
    );
    assert_eq!(
        s.pick(&tag(&[&low]), &sel, &p, now + Duration::from_secs(16))
            .unwrap()
            .id,
        "a"
    );
    assert_eq!(s.pick(&tag(&[&low, &high]), &selection("m"), &p, now).unwrap().id, "b");
}

#[test]
fn provider_order_ranks_unbound_picks_and_never_moves_a_bound_session() {
    let text = "routing:\n  providers:\n    order: [claude/a, [claude/b, claude/c]]\n";
    let cfg = ck_config::Config::parse(text).unwrap();
    // `b`'s priority does not lift it over the first tier.
    let (a, b, c) = (
        cred("a", serde_json::json!({})),
        cred("b", serde_json::json!({"priority": 9})),
        cred("c", serde_json::json!({})),
    );
    let p = Policy {
        strategy: Strategy::RoundRobin,
        session_affinity: true,
        providers: cfg.routing.providers.clone(),
        ..Default::default()
    };
    let session = |id: &str| Selection {
        session: Some(id.into()),
        ..selection("m")
    };
    let now = Instant::now();
    let mut s = Scheduler::default();
    // Without `a`, the second tier balances new sessions.
    let one = s.pick(&tag(&[&b, &c]), &session("one"), &p, now).unwrap().id.clone();
    let two = s.pick(&tag(&[&b, &c]), &session("two"), &p, now).unwrap().id.clone();
    assert_ne!(one, two);
    // `a` recovers: bound sessions stay where they are, new ones go to `a`.
    for _ in 0..3 {
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &session("one"), &p, now).unwrap().id, one);
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &session("two"), &p, now).unwrap().id, two);
    }
    assert_eq!(s.pick(&tag(&[&a, &b, &c]), &session("three"), &p, now).unwrap().id, "a");
}

fn fixture_creds(case: &Value) -> Vec<Credential> {
    ["a", "b", "c"]
        .iter()
        .map(|id| {
            let mut c = cred(id, serde_json::json!({}));
            if let Some(p) = case["priorities"][*id].as_str() {
                c.attributes.insert("priority".into(), p.into());
            }
            c
        })
        .collect()
}

/// The selection a fixture step's headers and payload resolve to.
fn step_selection(case: &Value, step: &Value) -> Selection {
    let lcp_case = case["lcp"].as_bool().unwrap_or_default();
    let mut headers = axum::http::HeaderMap::new();
    for pair in step["headers"].as_array().into_iter().flatten() {
        headers.append(
            axum::http::HeaderName::from_bytes(pair[0].as_str().unwrap().as_bytes()).unwrap(),
            pair[1].as_str().unwrap().parse().unwrap(),
        );
    }
    let payload = step["payload"].as_str().unwrap_or_default().as_bytes();
    let format = ck_provider::format::Format::parse(case["format"].as_str().unwrap_or("openai")).unwrap();
    let caller = match step["caller"].as_str() {
        Some(c) => c,
        None => case["caller"].as_str().unwrap_or_default(),
    };
    let caller = if lcp_case { caller } else { "" };
    let session = ck_provider::session::resolve(format, &headers, payload, None, caller);
    // dispatch::run's LCP step.
    let lcp = (lcp_case && !session.explicit)
        .then(|| ck_provider::session::lcp::lcp_request(format.as_str(), payload, caller))
        .flatten()
        .map(std::sync::Arc::new);
    Selection {
        session: session.id,
        session_parent: session.parent,
        session_fork: session.fork,
        lcp,
        ..selection("m")
    }
}

fn step_outcome(step: &Value, op: &str) -> Outcome {
    if op.ends_with("ok") {
        Outcome::Success
    } else {
        let status = step["status"].as_u64().unwrap() as u16;
        let scope = if status >= 500 {
            FailureScope::Credential
        } else {
            FailureScope::Request
        };
        let mut e = ExecError::local(status, scope, step["message"].as_str().unwrap());
        e.headers.insert("content-type", "text/plain".parse().unwrap());
        Outcome::Failure(e)
    }
}

/// Runs a case's steps in order on one scheduler, checking each pick and its metadata.
fn replay_case(case: &Value) {
    let name = case["name"].as_str().unwrap();
    let creds = fixture_creds(case);
    let policy = Policy {
        strategy: Strategy::FillFirst,
        session_affinity: true,
        session_affinity_subagents: case["subagent_affinity"].as_bool().unwrap(),
        ..Default::default()
    };
    let mut s = Scheduler::default();
    let now = Instant::now();
    for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
        let sel = step_selection(case, step);
        let find = |id: &str| creds.iter().find(|c| c.id == id).unwrap();
        match step["op"].as_str().unwrap() {
            op @ ("pick" | "pick_ok" | "pick_fail") => {
                let available: Vec<&Credential> = step["available"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| find(id.as_str().unwrap()))
                    .collect();
                let (picked, bound) = s
                    .pick_session(&tag(&available), &sel, &policy, &|_| Windows::default(), now)
                    .unwrap();
                assert_eq!(picked.id, step["picked"].as_str().unwrap(), "{name} step {i}");
                // The metadata Go's pickLCP wrote, as the attempt reports it.
                let got = bound.as_ref().map(|m| {
                    let (node_kind, fork, compaction) = m.node();
                    serde_json::json!({
                        "session": m.session, "parent": m.parent, "node_kind": node_kind,
                        "fork": fork, "compaction": compaction, "generation": m.access,
                    })
                });
                assert_eq!(got.as_ref(), step.get("lcp"), "{name} step {i} lcp");
                if op != "pick" {
                    let picked = picked.clone();
                    s.session_result(&picked, &sel, &step_outcome(step, op), &policy, bound.as_ref(), now);
                }
            }
            op => {
                s.session_result(
                    find(step["auth"].as_str().unwrap()),
                    &sel,
                    &step_outcome(step, op),
                    &policy,
                    None,
                    now,
                );
            }
        }
    }
}

/// Go `SessionAffinitySelector` (`Enrich`, `Pick` with fill-first, `OnResult`):
/// goldens from tests/reference/server/main.go.
#[test]
fn session_affinity_matches_go_selector() {
    let fixture: Value = serde_json::from_str(include_str!("../../fixtures/server_go.json")).unwrap();
    let cases = fixture["affinity"].as_array().unwrap();
    assert_eq!(cases.len(), 25);
    for case in cases {
        replay_case(case);
    }
}

/// The failure of a request picked before a policy change removes nothing bound
/// after it, though the change replaced the matcher.
#[test]
fn delayed_failure_keeps_binding_made_after_policy_change() {
    let a = cred("a", serde_json::json!({}));
    let p = Policy {
        session_affinity: true,
        ..Default::default()
    };
    let next = Policy {
        session_affinity_ttl: Duration::from_secs(600),
        ..p.clone()
    };
    let now = Instant::now();
    let mut s = Scheduler::default();
    let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
    let request = ck_provider::session::lcp::lcp_request("openai", body, "client-key").unwrap();
    let sel = Selection {
        lcp: Some(std::sync::Arc::new(request.clone())),
        ..selection("m")
    };
    let ranks = |_: &Credential| Windows::default();
    let mut old = None;
    for _ in 0..5 {
        old = s.pick_session(&tag(&[&a]), &sel, &p, &ranks, now).unwrap().1;
    }
    let old = old.unwrap();
    s.configure(&p, &next);
    let fresh = s
        .pick_session(&tag(&[&a]), &sel, &next, &ranks, now)
        .unwrap()
        .1
        .unwrap();
    assert!(fresh.access > old.access, "{} after {}", fresh.access, old.access);
    let failure = Outcome::Failure(ExecError::local(500, FailureScope::Credential, "boom"));
    s.session_result(&a, &sel, &failure, &p, Some(&old), now);
    let namespace = request.namespace("m");
    let kept = s.sel().lcp_find(&namespace, request.prepared(), now);
    assert_eq!(kept.map(|m| m.auth), Some("a".to_owned()));
}

/// After session affinity is turned off, a request picked while it was on binds
/// nothing: neither its result nor a retry under its policy.
#[test]
fn leases_from_before_disabling_affinity_bind_nothing() {
    let a = cred("a", serde_json::json!({}));
    let on = Policy {
        session_affinity: true,
        ..Default::default()
    };
    let off = Policy::default();
    let now = Instant::now();
    let mut s = Scheduler::default();
    s.configure(&off, &on);
    let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
    let request = ck_provider::session::lcp::lcp_request("openai", body, "client-key").unwrap();
    let namespace = request.namespace("m");
    let lcp = Selection {
        lcp: Some(std::sync::Arc::new(request.clone())),
        ..selection("m")
    };
    let explicit = Selection {
        session: Some("s1".into()),
        ..selection("m")
    };
    let ranks = |_: &Credential| Windows::default();
    let bound = s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1;
    assert!(bound.is_some());
    s.configure(&on, &off);
    assert!(s.sel().lcp_find(&namespace, request.prepared(), now).is_none());
    s.session_result(&a, &lcp, &Outcome::Success, &on, bound.as_ref(), now);
    s.session_result(&a, &explicit, &Outcome::Success, &on, None, now);
    let retry = s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1;
    assert!(retry.is_none());
    s.pick_session(&tag(&[&a]), &explicit, &on, &ranks, now);
    assert!(s.sel().lcp_find(&namespace, request.prepared(), now).is_none());
    assert!(
        s.sel()
            .affinity_get(&session_keys(&explicit).unwrap().primary, now)
            .is_none()
    );
    // Turning it back on binds again.
    s.configure(&off, &on);
    assert!(s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1.is_some());
}

#[test]
fn policy_change_resets_rotation_and_affinity_but_keeps_cooldowns() {
    let a = cred("a", serde_json::json!({}));
    let b = cred("b", serde_json::json!({}));
    let p = Policy {
        session_affinity: true,
        ..Default::default()
    };
    let now = Instant::now();
    let mut s = Scheduler::default();
    let mut selection = selection("m");
    selection.session = Some("session".into());
    assert_eq!(s.pick(&tag(&[&a, &b]), &selection, &p, now).unwrap().id, "a");
    s.record(
        &a,
        "other",
        &Outcome::Failure(ExecError::local(429, FailureScope::Model, "quota")),
        &p,
        now,
    );
    let mut next = p.clone();
    next.request_retry = 2;
    s.configure(&p, &next);
    assert!(
        !s.sel().upstream().rotations_is_empty(),
        "retry-only change preserves selector state"
    );
    assert!(!s.sel().affinity_is_empty());
    next.session_affinity_ttl = Duration::from_secs(5);
    s.configure(&p, &next);
    assert!(s.sel().upstream().rotations_is_empty());
    assert!(s.sel().affinity_is_empty());
    assert_eq!(s.wait(&a, "other", now), Some(Duration::from_secs(1)));
}
