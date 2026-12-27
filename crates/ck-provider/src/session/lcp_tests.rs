//! Goldens recorded from Go's own LCP tests (sdk/cliproxy/session/lcp_test.go,
//! lcp_lookup_test.go and the sdk/cliproxy/auth selector tests): every outermost call
//! of the public surface with its inputs, the matcher clock and its result, replayed
//! here call by call. The recorder is tests/reference/lcp/zz_trace.go.

use base64::Engine;
use serde_json::Value;

use super::*;

fn trace() -> Vec<Value> {
    let packed = include_bytes!("../../tests/fixtures/lcp_go.jsonl.zst");
    let text = zstd::stream::decode_all(&packed[..]).unwrap();
    String::from_utf8(text)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn bytes(v: &Value) -> Vec<u8> {
    match v.as_str() {
        Some(s) => base64::engine::general_purpose::STANDARD.decode(s).unwrap(),
        None => Vec::new(),
    }
}

fn turns(v: &Value) -> Vec<Turn> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|t| Turn {
            role: t["role"].as_str().unwrap().into(),
            parts: t["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| Part {
                    kind: p["kind"].as_str().unwrap().into(),
                    mime: p["mime"].as_str().unwrap().into(),
                    value: bytes(&p["value"]),
                    digest: p["digest"].as_str().unwrap().into(),
                    original_size: p["original_size"].as_i64().unwrap(),
                    sampled: p["sampled"].as_bool().unwrap(),
                })
                .collect(),
        })
        .collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

fn hex(digest: &Fingerprint) -> String {
    String::from_utf8(hex_digest(digest).to_vec()).unwrap()
}

fn hexes(digests: &[Fingerprint]) -> Vec<String> {
    digests.iter().map(hex).collect()
}

#[test]
fn canonical_turns_and_fingerprints_match_go() {
    let (mut extracts, mut fingerprints) = (0, 0);
    for r in trace() {
        match r["op"].as_str().unwrap() {
            "extract" => {
                extracts += 1;
                let got = extract(r["format"].as_str().unwrap(), &bytes(&r["payload"]));
                assert_eq!(got, turns(&r["turns"]), "{} {}", r["test"], r["format"]);
            }
            "fingerprint" => {
                fingerprints += 1;
                let turn = turns(&Value::Array(vec![r["turn"].clone()])).remove(0);
                assert_eq!(
                    hex(&fingerprint(&normalize_turn(&turn))),
                    r["out"].as_str().unwrap(),
                    "{}",
                    r["test"]
                );
            }
            "prepare" | "prepare_ext" => {
                let input = turns(&r["turns"]);
                let input: Vec<_> = input.iter().map(normalize_turn).collect();
                let got = prepare(&input);
                assert_eq!(hexes(&got.fingerprints), strings(&r["fps"]), "{}", r["m"]);
                assert_eq!(got.min_prefix, r["min"].as_u64().unwrap() as usize);
                if r["op"] == "prepare_ext" {
                    assert_eq!(hexes(&got.tails), strings(&r["tails"]));
                    let environment = got.environment.as_ref().map(hex).unwrap_or_default();
                    assert_eq!(environment, r["env"].as_str().unwrap());
                }
            }
            _ => {}
        }
    }
    assert!(extracts >= 80 && fingerprints >= 20, "{extracts} {fingerprints}");
}

/// Past the turn cap only the tail window and the system turns are still read.
#[test]
fn turns_past_the_cap_reach_the_tails_and_the_environment() {
    let turn = |role: &str, text: String| Turn {
        role: role.into(),
        parts: vec![Part {
            kind: "text".into(),
            value: text.into_bytes(),
            ..Part::default()
        }],
    };
    let mut turns: Vec<Turn> = (0..MAX_TURNS + 40).map(|i| turn("user", format!("turn {i}"))).collect();
    let late = MAX_TURNS + 4;
    turns[0] = turn("system", "first".into());
    turns[late] = turn("system", "late".into());
    let turns: Vec<_> = turns.iter().map(normalize_turn).collect();
    let got = prepare(&turns);
    let all: Vec<Fingerprint> = turns.iter().map(fingerprint).collect();
    assert_eq!(got.fingerprints, all[..MAX_TURNS]);
    assert_eq!(got.tails, all[all.len() - PROBE_WINDOW..]);
    let system_only = prepare(&[turns[0].clone(), turns[late].clone()]);
    assert_eq!(got.environment, system_only.environment);
}

/// Go `TestNormalizeCanonicalTurnToolPartsDigestTieBreak`.
#[test]
fn tool_parts_sort_by_value_then_digest() {
    let part = |digest: &str| Part {
        kind: "tool:call".into(),
        value: b"same_value".to_vec(),
        digest: digest.into(),
        ..Part::default()
    };
    let one = Turn {
        role: "assistant".into(),
        parts: vec![part("digest_b"), part("digest_a")],
    };
    let two = Turn {
        role: "assistant".into(),
        parts: vec![part("digest_a"), part("digest_b")],
    };
    assert_eq!(normalize_turn(&one).parts[0].digest, "digest_a");
    assert_eq!(normalize_turn(&two).parts[0].digest, "digest_a");
    assert_eq!(fingerprint(&normalize_turn(&one)), fingerprint(&normalize_turn(&two)));
}

/// A Gemini turn nested far deeper than any conversation skips the matcher instead of
/// recursing once per level, on a stack the size of an async worker's (2 MiB).
#[test]
fn deeply_nested_turns_skip_the_matcher_without_overflowing() {
    let deep = |levels: usize| {
        format!(
            r#"{{"contents":[{{"role":"user","parts":{}{{"text":"hi"}}{}}}]}}"#,
            "[".repeat(levels),
            "]".repeat(levels)
        )
    };
    let object = |levels: usize| {
        format!(
            r#"{{"contents":[{{"role":"user","parts":[{{"functionCall":{}1{}}}]}}]}}"#,
            r#"{"a":"#.repeat(levels),
            "}".repeat(levels)
        )
    };
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            assert!(lcp_request("gemini", deep(200_000).as_bytes(), "client-key").is_none());
            assert!(lcp_request("gemini", object(3_000).as_bytes(), "client-key").is_none());
            // At the ceiling the request is still matched.
            assert!(lcp_request("gemini", deep(json::MAX_NESTING - 4).as_bytes(), "client-key").is_some());
            assert!(lcp_request("gemini", deep(json::MAX_NESTING - 3).as_bytes(), "client-key").is_none());
        })
        .unwrap()
        .join()
        .unwrap();
}

/// ck-data-control's matcher over the turns prepared here.
mod matcher {
    use std::time::{Duration, Instant};

    use ck_data_control::lcp::{Limits, Matcher};

    use super::super::*;

    fn texts(values: &[&str]) -> Prepared {
        let turns: Vec<Turn> = values
            .iter()
            .map(|v| Turn {
                role: "user".into(),
                parts: vec![Part {
                    kind: "text".into(),
                    value: v.as_bytes().to_vec(),
                    ..Part::default()
                }],
            })
            .map(|turn| normalize_turn(&turn))
            .collect();
        prepare(&turns)
    }

    /// A conversation that fails over to another credential stays one session.
    #[test]
    fn an_extension_on_another_credential_keeps_the_session() {
        let now = Instant::now();
        let ns = "lcp:v1::openai::gpt-4o::caller";
        let mut m = Matcher::new(Limits {
            ttl: Duration::from_secs(600),
            ..Limits::default()
        });
        let first = m.bind(ns, &texts(&["turnA"]), "auth-b", now).unwrap();
        let grown = m.bind(ns, &texts(&["turnA", "turnB"]), "auth-a", now).unwrap();
        assert_eq!(grown.session, first.session);
    }

    /// A match keeps the matched prefix alive, and nothing outlives its last use by the ttl.
    #[test]
    fn a_match_refreshes_the_prefix_until_its_ttl_passes() {
        let t0 = Instant::now();
        let minutes = |n: u64| t0 + Duration::from_secs(60 * n);
        let ns = "lcp:v1::openai::gpt-4o::caller";
        let mut m = Matcher::new(Limits {
            ttl: Duration::from_secs(600),
            ..Limits::default()
        });
        m.bind(ns, &texts(&["turn1"]), "auth-a", t0).unwrap();
        // Both groups live until minute 15; matching the longer one keeps only it alive.
        m.bind(ns, &texts(&["turn1", "turn2"]), "auth-a", minutes(5)).unwrap();
        let hit = m.find(ns, &texts(&["turn1", "turn2", "turn3"]), minutes(12)).unwrap();
        assert_eq!((hit.prefix_length, hit.fork), (2, false));
        assert!(
            m.find(ns, &texts(&["turn1"]), minutes(16)).is_some(),
            "the extension keeps the prefix"
        );
        assert!(m.find(ns, &texts(&["turn1", "turn2"]), minutes(27)).is_none());
    }
}
