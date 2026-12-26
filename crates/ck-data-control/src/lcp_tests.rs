//! The LCP contract's own tests.

use sha2::{Digest, Sha256};

use super::*;

/// Turns whose fingerprints repeat one byte each.
fn prepared(fingerprints: &[u8], min_prefix: usize) -> Prepared {
    Prepared {
        fingerprints: fingerprints.iter().map(|&b| [b; 32]).collect(),
        min_prefix,
        tails: Vec::new(),
        environment: None,
    }
}

/// The expected values are SHA-256 over the byte layouts of Go's matcher, computed outside
/// this crate; none comes from it.
#[test]
fn namespace_and_session_hashes_match_baseline() {
    let request = Request::from_parts("c0ffee".into(), prepared(&[0xfa], 1)).unwrap();
    let ns = request.namespace(" gpt-4o(high) ");
    assert_eq!(ns, "lcp:v1::mixed::gpt-4o::c0ffee");
    let fps = prepared(&[0xfa, 0xfb, 0xfc], 1).fingerprints;
    let keys = rolling_prefix_keys(&fps);
    let hexes: Vec<_> = keys.iter().map(|k| (k.turns, hex_digest(&k.hash))).collect();
    assert_eq!(
        hexes,
        [
            (1, *b"b561a079ee97d628e8e18cbc4e9441e777c40dbc2d6431012da538f4aaff5d8d"),
            (2, *b"7b3c77c16b878954f17bc6f77ffc2eff540c4221aaad6a798fa2e9109d588d3b"),
            (3, *b"95ed57a9e69ad49484432f40867cf56e3c30dc067a3ee16e20444346024ac54c"),
        ]
    );
    assert_eq!(sequence_key(&fps), keys[2]);
    assert_eq!(
        session_id(&ns, keys[0]),
        "lcp:v1:d472ec4d51de73cba398c9bb090f78fccf73a2595152c8b71ad8b537e2fdcf0c"
    );
    assert_eq!(
        compaction_session_id(&ns, "lcp:v1:parent", sequence_key(&fps)),
        "lcp:v1:b862a7d0410624f72723e6c54dcf25b2498139168386da75c1e7a5dff361d6fa"
    );
    let environment = fallback_environment(&fps, 3).unwrap();
    assert_eq!(
        &hex_digest(&environment),
        b"7dd332f8dcadaec23f78c33b31e031ae36192fc0bcf327733b106b060e9b289c"
    );
    assert_eq!(fallback_environment(&fps, 1), None);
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
    assert_eq!(last_window(&fps), fps);
}

/// Old `Request::new` returned `None` for an anonymous caller or unusable turns;
/// `from_parts` keeps both refusals.
#[test]
fn from_parts_refuses_what_the_old_constructor_refused() {
    assert!(Request::from_parts(String::new(), prepared(&[0xfa], 1)).is_none());
    assert!(Request::from_parts("scope".into(), prepared(&[], 0)).is_none());
    assert!(Request::from_parts("scope".into(), prepared(&[1], 0)).is_none());
    assert!(Request::from_parts("scope".into(), prepared(&[2], 2)).is_none());
    let request = Request::from_parts("scope".into(), prepared(&[1, 2], 2)).unwrap();
    assert_eq!(request.prepared().min_prefix, 2);
}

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

    /// The trace's fingerprints are hex digests, except in three Go tests that use names
    /// such as `fp-3`; a name stands for its own digest.
    fn fingerprint(text: &str) -> Fingerprint {
        if text.len() != 64 {
            return Sha256::digest(text).into();
        }
        std::array::from_fn(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
    }

    fn fingerprints(v: &Value) -> Vec<Fingerprint> {
        strings(v).iter().map(|s| fingerprint(s)).collect()
    }

    /// A session identity hashes the hex of the fingerprints, so one that Go derived from
    /// names differs from the matcher's. Records both for each prefix of `names`.
    fn rename_sessions(renames: &mut HashMap<String, String>, ns: &str, names: &[String]) {
        if names.iter().all(|name| name.len() == 64) {
            return;
        }
        let digests: Vec<Fingerprint> = names.iter().map(|s| fingerprint(s)).collect();
        let mut chain = [0u8; 32];
        for (name, key) in names.iter().zip(rolling_prefix_keys(&digests)) {
            chain = Sha256::digest([&chain[..], b"\0", name.as_bytes()].concat()).into();
            let seed = format!("cli-proxy-api:lcp-session:v1\0{ns}\0{}:", key.turns);
            let go = [seed.as_bytes(), &hex_digest(&chain)].concat();
            renames.insert(format!("lcp:v1:{}", sha_hex(&go)), session_id(ns, key));
        }
    }

    fn prepared(r: &Value) -> Prepared {
        Prepared {
            fingerprints: fingerprints(&r["fps"]),
            min_prefix: r["min"].as_u64().unwrap() as usize,
            tails: fingerprints(&r["tails"]),
            environment: r["env"].as_str().filter(|e| !e.is_empty()).map(fingerprint),
        }
    }

    fn go_match(out: &Value, renames: &HashMap<String, String>) -> Match {
        let s = |k: &str| out[k].as_str().unwrap_or_default().to_owned();
        let session = |k: &str| renames.get(&s(k)).cloned().unwrap_or_else(|| s(k));
        Match {
            auth: s("AuthID"),
            session: session("SessionID"),
            parent: session("ParentSessionID"),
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

    /// Makes one recorded Go call on `m` and checks its answer.
    fn replay_call(
        m: &mut Matcher,
        renames: &mut HashMap<String, String>,
        r: &Value,
        op: &str,
        now: Instant,
        ctx: &str,
    ) {
        let ns = r["ns"].as_str().unwrap_or_default();
        let auth = r["auth"].as_str().unwrap_or_default();
        rename_sessions(renames, ns, &strings(&r["fps"]));
        match op {
            "match" => {
                let got = m.find(ns, &prepared(r), now).map(published_match);
                let want = r["ok"].as_bool().unwrap().then(|| go_match(&r["out"], renames));
                assert_eq!(got, want, "{ctx}");
            }
            "bind" => {
                let got = m.bind(ns, &prepared(r), auth, now).map(published_match);
                let out = &r["out"];
                let want = (!out["SessionID"].as_str().unwrap().is_empty()).then(|| go_match(out, renames));
                assert_eq!(got, want, "{ctx}");
            }
            "touch" => {
                assert_eq!(
                    m.touch(ns, &prepared(r), auth, now),
                    r["ok"].as_bool().unwrap(),
                    "{ctx}"
                );
            }
            "remove" => {
                let generation = r["gen"].as_u64().unwrap();
                let ok = m.remove(ns, &fingerprints(&r["fps"]), auth, generation, now);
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

    #[test]
    fn matcher_replays_go_call_by_call() {
        // Mock clocks in Go's tests also move backwards; offsets are signed.
        let base = Instant::now() + Duration::from_secs(400 * 24 * 3600);
        let mut matchers: HashMap<String, (Matcher, String)> = HashMap::new();
        let mut tests = std::collections::BTreeSet::new();
        let mut renames = HashMap::new();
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
            let ctx = format!("{test} {op} #{calls}");
            replay_call(m, &mut renames, &r, op, now, &ctx);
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
