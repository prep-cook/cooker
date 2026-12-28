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

#[test]
fn a_request_needs_a_caller_and_usable_turns() {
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
            "invalidate" => m.retain(|bound| bound != auth),
            "clear" => m.reset(m.limits()),
            // Go's session lookup, which this matcher does not have, and what ck-provider replays.
            "lookup" | "prepare" | "prepare_ext" => {}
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
            (Duration::from_secs(3600), 10, DEFAULT_MAX_GROUPS, 10)
        );
    }
}

/// The groups compaction matching visits, which is its work under the selector's lock.
mod compaction_work {
    use std::time::{Duration, Instant};

    use super::super::*;

    const NS: &str = "ns";

    fn matcher() -> Matcher {
        Matcher::new(Limits::default())
    }

    fn turn(name: &str) -> Fingerprint {
        Sha256::digest(name).into()
    }

    /// A conversation of the named turns, all of them after the system turns.
    fn turns<S: AsRef<str>>(names: &[S]) -> Prepared {
        Prepared {
            fingerprints: names.iter().map(|name| turn(name.as_ref())).collect(),
            min_prefix: 1,
            ..Prepared::default()
        }
    }

    /// Binds `count` conversations that end with `end` after two turns of their own.
    fn prime(m: &mut Matcher, label: &str, count: usize, end: [&str; 2], now: Instant) {
        for i in 0..count {
            let own = [format!("{label} {i} first"), format!("{label} {i} second")];
            let names = [own[0].as_str(), own[1].as_str(), end[0], end[1]];
            m.bind(NS, &turns(&names), "primed", now).unwrap();
        }
    }

    /// The comparisons that keep the 17 candidates of a tie that is too wide: each one with
    /// those before it.
    const TIE: usize = 17 * 16 / 2;

    fn find(m: &mut Matcher, request: &Prepared, now: Instant) -> (Option<Match>, usize) {
        compaction::VISITED.set(0);
        let found = m.find(NS, request, now);
        (found, compaction::VISITED.get())
    }

    /// Every adjacent pair of the request's last turns ends 15 stored conversations, one
    /// fewer than fill a bucket, and all of them tie.
    #[test]
    fn a_tie_across_many_conversations_is_refused_without_comparing_them() {
        let now = Instant::now();
        let names: Vec<String> = (0..33).map(|i| format!("turn {i}")).collect();
        let request = turns(&names);
        let mut m = matcher();
        // The request leaves this one after 32 turns, so any position in its tail may match.
        let mut known = names[..32].to_vec();
        known.push("another end".into());
        m.bind(NS, &turns(&known), "known", now).unwrap();
        for end in 2..33 {
            prime(&mut m, &format!("pair {end}"), 15, [&names[end - 1], &names[end]], now);
        }
        let (found, visited) = find(&mut m, &request, now);
        let found = found.unwrap();
        assert_eq!((found.auth.as_str(), found.fork), ("known", true));
        assert_eq!(visited, 31 * 15 + TIE);
        prime(&mut m, "unrelated", 2000, ["x", "y"], now);
        assert_eq!(find(&mut m, &request, now).1, visited, "the others add no work");
        // A longer overlap still wins over a tie that is too wide.
        let longer = turns(&["before", names[1].as_str(), &names[2], &names[3]]);
        m.bind(NS, &longer, "longer", now).unwrap();
        let (found, visited) = find(&mut m, &request, now);
        let found = found.unwrap();
        assert_eq!((found.auth.as_str(), found.compaction), ("longer", true));
        assert_eq!((found.prefix_length, visited), (3, 31 * 15 + 1 + TIE));
    }

    /// Seventeen tied sessions are refused even when they are one lineage, whose leaf would
    /// be the answer.
    #[test]
    fn a_tie_that_is_too_wide_is_refused_within_one_lineage() {
        let now = Instant::now();
        let mut m = matcher();
        m.bind(NS, &turns(&["a", "b", "p", "q"]), "root", now).unwrap();
        for i in 1..16 {
            let summary = format!("summary {i}");
            let link = m.bind(NS, &turns(&[summary.as_str(), "p", "q"]), "link", now).unwrap();
            assert!(link.compaction, "{i}");
        }
        // It continues the sixteen others and ends with a pair of its own.
        let last = turns(&["summary 16", "p", "q", "r", "s"]);
        assert!(m.bind(NS, &last, "last", now).unwrap().compaction);
        let known = turns(&["later summary", "p", "q", "x", "r", "another end"]);
        m.bind(NS, &known, "known", now).unwrap();
        let request = turns(&["later summary", "p", "q", "x", "r", "s"]);
        let found = find(&mut m, &request, now).0.unwrap();
        assert_eq!((found.auth.as_str(), found.fork), ("known", true));
    }

    /// A request that continues both a conversation and its compaction belongs to the
    /// compaction, found through the lineage alone.
    #[test]
    fn the_leaf_of_a_lineage_is_found_without_the_other_conversations() {
        let now = Instant::now();
        let mut m = matcher();
        m.bind(NS, &turns(&["a", "b", "p", "q"]), "root", now).unwrap();
        let leaf = m.bind(NS, &turns(&["summary", "p", "q"]), "leaf", now).unwrap();
        assert!(leaf.compaction);
        let request = turns(&["later summary", "p", "q", "r"]);
        for unrelated in [0, 2000] {
            prime(&mut m, "unrelated", unrelated, ["x", "y"], now);
            let (found, visited) = find(&mut m, &request, now);
            let found = found.unwrap();
            assert_eq!((found.auth.as_str(), &found.parent), ("leaf", &leaf.session));
            assert_eq!(visited, 4, "both candidates, their comparison and one parent");
        }
    }

    /// A tail that too many conversations share is given up at the first one too many, and
    /// expired ones are passed over once.
    #[test]
    fn a_shared_tail_is_read_up_to_its_limit() {
        let now = Instant::now();
        let request = turns(&["summary", "p", "q"]);
        let mut m = matcher();
        prime(&mut m, "shared", 2000, ["p", "q"], now);
        assert_eq!(find(&mut m, &request, now), (None, MAX_TAILS_PER_KEY + 1));

        let mut m = matcher();
        prime(&mut m, "shared", 20, ["p", "q"], now);
        let later = now + m.limits().ttl + Duration::from_secs(1);
        assert_eq!(find(&mut m, &request, later), (None, 20));
        assert_eq!(find(&mut m, &request, later), (None, 0));
    }

    /// Expired conversations count toward what one lookup reads. A tail with more entries
    /// than that has no match, not even the live one already read; the next lookup goes on
    /// without the expired ones that were read.
    #[test]
    fn expired_conversations_are_read_in_bounded_steps() {
        let now = Instant::now();
        let mut m = matcher();
        let ttl = m.limits().ttl;
        let kept = turns(&["kept first", "kept second", "p", "q"]);
        m.bind(NS, &kept, "kept", now).unwrap();
        prime(&mut m, "expired", 99, ["p", "q"], now);
        assert!(m.touch(NS, &kept, "kept", now + ttl / 2));
        let later = now + ttl + Duration::from_secs(1);
        let request = turns(&["summary", "p", "q"]);
        assert_eq!(find(&mut m, &request, later), (None, 64));
        let (found, visited) = find(&mut m, &request, later);
        assert_eq!((found.unwrap().auth.as_str(), visited), ("kept", 1 + 99 - 63));
    }
}

fn conversation(id: u32, messages: u32) -> Prepared {
    let fingerprints = std::iter::once([255; 32])
        .chain((0..messages).map(|turn| {
            let mut fp = [0; 32];
            fp[..4].copy_from_slice(&id.to_le_bytes());
            fp[4..8].copy_from_slice(&turn.to_le_bytes());
            fp
        }))
        .collect();
    Prepared {
        fingerprints,
        min_prefix: 2,
        ..Prepared::default()
    }
}

#[test]
fn twenty_thousand_conversations_keep_their_account_for_the_ttl() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let before_expiry = now + matcher.limits().ttl - Duration::from_secs(1);
    for id in 0..20_000 {
        let auth = format!("synthetic-credential-{id:032x}");
        for turn in 0..10 {
            matcher
                .bind("scope", &conversation(id, 1 + 2 * turn), &auth, now)
                .unwrap();
        }
    }
    for id in 0..20_000 {
        let next = matcher.find("scope", &conversation(id, 21), before_expiry);
        assert_eq!(
            next.map(|found| found.auth),
            Some(format!("synthetic-credential-{id:032x}")),
            "conversation {id}"
        );
    }
}

#[test]
fn capacity_evicts_the_least_recently_used_binding() {
    let mut matcher = Matcher::new(Limits {
        max_groups: 2,
        ..Limits::default()
    });
    let now = Instant::now();
    let (a, b, c) = (conversation(0, 3), conversation(1, 3), conversation(2, 3));
    matcher.bind("scope", &a, "a", now).unwrap();
    matcher.bind("scope", &b, "b", now).unwrap();
    matcher.find("scope", &a, now).unwrap();
    matcher.bind("scope", &c, "c", now).unwrap();
    assert!(matcher.find("scope", &b, now).is_none());
    assert_eq!(matcher.find("scope", &a, now).unwrap().auth, "a");
    assert_eq!(matcher.find("scope", &c, now).unwrap().auth, "c");
}

#[test]
fn an_earlier_turn_can_be_repeated_edited_or_compacted() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let original = conversation(0, 9);
    let shorter = conversation(0, 5);
    let session = matcher.bind("scope", &shorter, "a", now).unwrap().session;
    matcher.bind("scope", &original, "a", now).unwrap();
    let repeated = matcher.find("scope", &shorter, now).unwrap();
    assert_eq!(
        (repeated.session.as_str(), repeated.prefix_length),
        (session.as_str(), 6)
    );
    let mut edited = shorter.clone();
    edited.fingerprints[4] = [123; 32];
    let fork = matcher.find("scope", &edited, now).unwrap();
    assert_eq!((fork.auth.as_str(), fork.fork, fork.prefix_length), ("a", true, 4));
    let mut compacted = shorter;
    compacted.fingerprints.splice(1..4, [[123; 32]]);
    let found = matcher.find("scope", &compacted, now).unwrap();
    assert_eq!(
        (found.auth.as_str(), found.compaction, found.parent),
        ("a", true, session)
    );
    assert!(matcher.find("other", &compacted, now).is_none());
}

#[test]
fn a_shared_prefix_reranks_after_refresh_removal_and_expiry() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let ttl = matcher.limits().ttl;
    let (a, b, c) = (prepared(&[1, 2, 3], 1), prepared(&[1, 4, 5], 1), prepared(&[1, 6], 1));
    let common = prepared(&[1], 1);
    matcher.bind("scope", &a, "a", now).unwrap();
    matcher.bind("scope", &b, "b", now).unwrap();
    assert_eq!(matcher.find("scope", &common, now).unwrap().auth, "b");
    assert!(matcher.touch("scope", &a, "a", now));
    assert_eq!(matcher.find("scope", &common, now).unwrap().auth, "a");
    assert!(matcher.remove("scope", &a.fingerprints, "a", 0, now));
    assert_eq!(matcher.find("scope", &common, now).unwrap().auth, "b");
    matcher.bind("scope", &a, "a", now + ttl / 2).unwrap();
    // The extension refreshes its best prefix once; use a longer delay for the repeat.
    matcher.bind("scope", &c, "c", now + ttl / 2).unwrap();
    assert!(matcher.touch("scope", &c, "c", now + ttl));
    assert_eq!(matcher.find("scope", &common, now + ttl + ttl / 2).unwrap().auth, "c");
}

#[test]
fn a_tail_outside_the_path_is_replaced_on_touch() {
    let mut matcher = Matcher::new(Limits {
        max_turns: 3,
        ..Limits::default()
    });
    let now = Instant::now();
    let mut parent = prepared(&[1, 2, 3], 1);
    parent.tails = vec![[6; 32], [8; 32], [9; 32]];
    matcher.bind("scope", &parent, "a", now).unwrap();
    let old = prepared(&[7, 8, 9], 1);
    let new = prepared(&[7, 10, 11], 1);
    assert!(matcher.find("scope", &old, now).unwrap().compaction);
    parent.tails = vec![[6; 32], [10; 32], [11; 32]];
    assert!(matcher.touch("scope", &parent, "a", now));
    assert!(matcher.find("scope", &old, now).is_none());
    assert!(matcher.find("scope", &new, now).unwrap().compaction);
}

#[test]
fn variable_binding_bytes_also_evict_the_oldest() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let auth = "synthetic".repeat(125_000);
    for id in 0..40 {
        matcher.bind("scope", &conversation(id, 1), &auth, now).unwrap();
    }
    assert!(matcher.find("scope", &conversation(0, 1), now).is_none());
    assert!(matcher.find("scope", &conversation(39, 1), now).is_some());
}

#[path = "lcp/maintenance_tests.rs"]
mod maintenance;
