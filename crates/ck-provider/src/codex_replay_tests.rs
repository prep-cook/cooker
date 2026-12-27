//! The limits and owners of the reasoning replay cache. ck-translate's `tests/exec_codex`
//! replays whole turns.

/// Go's limits: an entry keeps at most 256 turns, dropping the oldest.
#[test]
fn entries_keep_the_newest_turns() {
    let cache = super::Cache::default();
    let call = |i: usize| format!(r#"{{"type":"function_call","call_id":"c{i}","name":"f","arguments":"{{}}"}}"#);
    for i in 0..300 {
        let marker = format!(r#"{{"type":"cpa_codex_replay_turn","id":"t{i}"}}"#);
        assert!(cache.append("m", "s", &[marker.into_bytes(), call(i).into_bytes()]));
    }
    // A repeated turn id is not stored twice.
    let again = br#"{"type":"cpa_codex_replay_turn","id":"t299"}"#.to_vec();
    cache.append("m", "s", &[again, call(299).into_bytes()]);
    let items = cache.get("m", "s").unwrap();
    assert_eq!(items.len(), 512);
    assert_eq!(items[0], br#"{"type":"cpa_codex_replay_turn","id":"t44"}"#);
    assert!(cache.get("m", "other").is_none());
}

/// Owners are the exact identities: credential ids that differ only by whitespace, or
/// principals holding the separator a joined encoding would use, never share replay.
#[test]
fn replay_owners_are_exact_identities() {
    use crate::codex_shape::replay_owner;
    assert_ne!(replay_owner("k", "account.json"), replay_owner("k", " account.json"));
    assert_ne!(replay_owner("k ", "c"), replay_owner("k", "c"));
    assert_ne!(replay_owner("a\0b", "c"), replay_owner("a", "b\0c"));
    assert_ne!(replay_owner("a:b", "c"), replay_owner("a", "b:c"));
    assert_ne!(replay_owner("ab", "c"), replay_owner("a", "bc"));
    assert_eq!(replay_owner("a\0b", "c"), replay_owner("a\0b", "c"));
}
