//! The LCP contract's own tests. The matcher replays (546ca49d lcp_tests.rs :117 and :209)
//! come with the matcher (track S).

use sha2::{Digest, Sha256};

use super::*;

fn prepared(fingerprints: &[&str], min_prefix: usize) -> Prepared {
    Prepared {
        fingerprints: fingerprints.iter().map(|s| (*s).to_owned()).collect(),
        min_prefix,
        tails: Vec::new(),
        environment: String::new(),
    }
}

/// The expected values were printed by the 546ca49d function bodies themselves
/// (crates/ck-server/src/scheduling/lcp.rs :79-89, :734-781 and the namespace format of
/// :807-813, with crates/ck-core/src/registry/dynamic.rs :46-58), extracted by line range
/// into a scratch program; none comes from this crate.
#[test]
fn namespace_and_session_hashes_match_baseline() {
    let request = Request::from_parts("c0ffee".into(), prepared(&["fa"], 1)).unwrap();
    let ns = request.namespace(" gpt-4o(high) ");
    assert_eq!(ns, "lcp:v1::mixed::gpt-4o::c0ffee");
    assert_eq!(
        session_id(&ns, "1:abc"),
        "lcp:v1:6087eab6b5ccbe1b038ff74b72060886491dd340f7774748fa387552aea22795"
    );
    assert_eq!(
        compaction_session_id(&ns, "lcp:v1:parent", "3:def"),
        "lcp:v1:e4c2b5cf4693d53efac30c0087aca4bdaa28fd4934a7faaf2fc637587d7261e5"
    );
    let fps: Vec<String> = ["fa", "fb", "fc"].iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(
        fallback_environment(&fps, 3),
        "ed52a6484f35e71452965bb9188fe6ebb0f4738745a90f2ca6db2d4191f905bd"
    );
    assert_eq!(fallback_environment(&fps, 1), "");
    assert_eq!(
        sha_hex(b"hello"),
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    let mut hash = Sha256::new();
    field(&mut hash, b"");
    field(&mut hash, b"abc");
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "32d361e45ee8e045218502adf7a4f470d1ca696bcf1c6fa94119aea451b62fc1"
    );
    assert_eq!(
        rolling_prefix_keys(&fps[..2]),
        [
            "1:8a6539d087c2f311ab94f2ae3db99e245067108202684b610f087fcf12af24e6",
            "2:660a8e48d8b7a000414ada202b2b456ad34d05ba3ba78c5b305f8e913f07df3e",
        ]
    );
    assert_eq!(
        sequence_key(&fps),
        "3:dde2fe9ad5d73760d59e9ecbbcce6857dd40bbe06b0a0192f43fafcfe8096d19"
    );
    assert_eq!(last_window(&fps), fps);
}

/// Old `Request::new` returned `None` for an anonymous caller or unusable turns
/// (lcp.rs :796-806); `from_parts` keeps both refusals.
#[test]
fn from_parts_refuses_what_the_old_constructor_refused() {
    assert!(Request::from_parts(String::new(), prepared(&["fa"], 1)).is_none());
    assert!(Request::from_parts("scope".into(), prepared(&[], 0)).is_none());
    assert!(Request::from_parts("scope".into(), prepared(&["sys"], 0)).is_none());
    assert!(Request::from_parts("scope".into(), prepared(&["a"], 2)).is_none());
    let request = Request::from_parts("scope".into(), prepared(&["sys", "a"], 2)).unwrap();
    assert_eq!(request.prepared().min_prefix, 2);
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/lcp_tests.rs (trace :14-22
// with the fixture path moved to ck-provider's copy; strings, prepared, go_match :54-84; the
// Matcher tests :116-221). Bodies unchanged.
mod matcher {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::super::*;

    fn trace() -> Vec<Value> {
        let packed = include_bytes!("../../ck-provider/tests/fixtures/lcp_go.jsonl.zst");
        let text = zstd::stream::decode_all(&packed[..]).unwrap();
        String::from_utf8(text)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn strings(v: &Value) -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect()
    }

    fn prepared(r: &Value) -> Prepared {
        Prepared {
            fingerprints: strings(&r["fps"]),
            min_prefix: r["min"].as_u64().unwrap() as usize,
            tails: strings(&r["tails"]),
            environment: r["env"].as_str().unwrap_or_default().into(),
        }
    }

    fn go_match(out: &Value) -> Match {
        let s = |k: &str| out[k].as_str().unwrap_or_default().to_owned();
        Match {
            auth: s("AuthID"),
            session: s("SessionID"),
            parent: s("ParentSessionID"),
            prefix_length: out["PrefixLength"].as_u64().unwrap_or_default() as usize,
            fork: out["IsFork"].as_bool().unwrap(),
            compaction: out["IsCompaction"].as_bool().unwrap(),
            node_kind: s("NodeKind"),
            access: out["AccessNumber"].as_u64().unwrap(),
            ..Match::default()
        }
    }

    fn published_match(mut matched: Match) -> Match {
        matched.group = 0; // The matcher-local dispatch handle is not in the Go trace.
        matched
    }

    #[test]
    fn matcher_replays_go_call_by_call() {
        // Mock clocks in Go's tests also move backwards; offsets are signed.
        let base = Instant::now() + Duration::from_secs(400 * 24 * 3600);
        let mut matchers: HashMap<String, (Matcher, String)> = HashMap::new();
        let mut tests = std::collections::BTreeSet::new();
        let mut calls = 0;
        for r in trace() {
            let op = r["op"].as_str().unwrap();
            if op == "new" {
                let test = r["test"].as_str().unwrap().to_owned();
                let matcher = Matcher::new(Limits {
                    ttl: Duration::from_nanos(r["ttl"].as_u64().unwrap()),
                    max_turns: r["max_turns"].as_u64().unwrap() as usize,
                    max_groups: r["max_groups"].as_u64().unwrap() as usize,
                    max_prefixes: r["max_prefixes"].as_u64().unwrap() as usize,
                });
                matchers.insert(r["m"].as_str().unwrap().to_owned(), (matcher, test));
                continue;
            }
            let Some(id) = r["m"].as_str() else { continue };
            let Some((m, test)) = matchers.get_mut(id) else {
                continue;
            };
            // These edit groups behind the public API (ported below through it). The
            // recorder leaves TestMerklePrefixMatcherConcurrentAccess out: its goroutines race.
            if [
                "TestMerklePrefixMatcher_LookupSession_ConflictingTrajectories",
                "TestMerklePrefixMatcher_LookupSession_PartialExpiration_ControllableClock",
            ]
            .iter()
            .any(|t| test.ends_with(t))
            {
                continue;
            }
            tests.insert(test.clone());
            calls += 1;
            let at = r["at"].as_i64().unwrap();
            let now = if at >= 0 {
                base + Duration::from_nanos(at as u64)
            } else {
                base - Duration::from_nanos(at.unsigned_abs())
            };
            let ns = r["ns"].as_str().unwrap_or_default();
            let auth = r["auth"].as_str().unwrap_or_default();
            let ctx = format!("{test} {op} #{calls}");
            match op {
                "match" => {
                    let got = m.find(ns, &prepared(&r), now).map(published_match);
                    let want = r["ok"].as_bool().unwrap().then(|| go_match(&r["out"]));
                    assert_eq!(got, want, "{ctx}");
                }
                "bind" => {
                    let got = m.bind(ns, &prepared(&r), auth, now).map(published_match);
                    let out = &r["out"];
                    let want = (!out["SessionID"].as_str().unwrap().is_empty()).then(|| go_match(out));
                    assert_eq!(got, want, "{ctx}");
                }
                "touch" => {
                    assert_eq!(
                        m.touch(ns, &prepared(&r), auth, now),
                        r["ok"].as_bool().unwrap(),
                        "{ctx}"
                    );
                }
                "remove" => {
                    let generation = r["gen"].as_u64().unwrap();
                    let ok = m.remove(ns, &strings(&r["fps"]), auth, generation, now);
                    assert_eq!(ok, r["ok"].as_bool().unwrap(), "{ctx}");
                }
                "invalidate" => m.invalidate(auth),
                "clear" => m.clear(),
                "lookup" => {
                    let got = m.lookup(r["session"].as_str().unwrap(), now);
                    let want = r["ok"]
                        .as_bool()
                        .unwrap()
                        .then(|| (strings(&r["auths"]), r["ns"].as_str().unwrap().to_owned()));
                    assert_eq!(got, want, "{ctx}");
                }
                "prepare" | "prepare_ext" => {}
                other => panic!("unknown op {other}"),
            }
        }
        assert!(
            calls > 900 && tests.len() > 80,
            "{calls} calls over {} tests",
            tests.len()
        );
    }

    /// Go `TestMerklePrefixMatcherConfigBoundsSanitization` and the constructor defaults.
    #[test]
    fn limits_default_and_cover_max_turns() {
        let m = Matcher::new(Limits {
            max_turns: 10,
            max_prefixes: 2,
            ..Limits::default()
        });
        let l = m.limits();
        assert_eq!(
            (l.ttl, l.max_turns, l.max_groups, l.max_prefixes),
            (Duration::from_secs(3600), 10, 4096, 10)
        );
    }
}
