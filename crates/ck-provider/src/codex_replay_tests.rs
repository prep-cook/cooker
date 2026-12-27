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
    assert_eq!(items[0].as_ref(), br#"{"type":"cpa_codex_replay_turn","id":"t44"}"#);
    assert!(cache.get("m", "other").is_none());
}

#[test]
fn replay_snapshots_share_kept_bytes_and_deletion_updates_accounting() {
    use super::*;
    let cache = Cache::default();
    let first = br#"{"type":"cpa_codex_replay_turn","id":"first"}"#.to_vec();
    let second = br#"{"type":"cpa_codex_replay_turn","id":"second"}"#.to_vec();
    assert!(cache.append("m", "s", std::slice::from_ref(&first)));
    let snapshot = cache.get("m", "s").unwrap();
    assert!(Arc::ptr_eq(&snapshot, &cache.get("m", "s").unwrap()));
    assert!(cache.append("m", "s", std::slice::from_ref(&second)));
    let new = cache.get("m", "s").unwrap();
    assert!(Arc::ptr_eq(&snapshot[0], &new[0]));
    assert_eq!(snapshot.len(), 1);
    assert_eq!(cache.lock().bytes, first.len() + second.len());
    cache.delete("m", "s");
    assert_eq!(cache.lock().bytes, 0);
    assert_eq!(new.len(), 2);
}

#[test]
fn replay_sweeps_unrelated_expired_entries_on_access() {
    use super::*;
    let cache = Cache::default();
    let now = Instant::now();
    let expired = now - TTL - Duration::from_secs(1);
    let item = Item::from(&b"payload"[..]);
    {
        let mut state = cache.lock();
        state.put(cache_key("m", "expired").unwrap(), vec![item.clone()], expired);
        state.put(cache_key("m", "active").unwrap(), vec![item], now);
        state.swept = Some(expired);
    }
    assert!(cache.get("m", "active").is_some());
    let state = cache.lock();
    assert_eq!(state.entries.len(), 1);
    assert_eq!(state.bytes, 7);
}

#[test]
fn replay_evicts_oldest_at_byte_cap_below_entry_cap() {
    use super::*;
    let now = Instant::now();
    let item = Item::from(vec![b'x'; 1 << 20]);
    let mut state = State::default();
    let full = MAX_BYTES / item.len();
    for i in 0..=full {
        state.put(i.to_string(), vec![item.clone()], now + Duration::from_secs(i as u64));
        if i + 1 == full {
            assert_eq!(state.bytes, MAX_BYTES);
        }
    }
    assert_eq!(state.bytes, EVICT_TO_BYTES);
    let first_kept = full + 1 - EVICT_TO_BYTES / item.len();
    assert!(!state.entries.contains_key(&(first_kept - 1).to_string()));
    assert!(state.entries.contains_key(&first_kept.to_string()));
    state.put("next".into(), vec![item], now + Duration::from_secs(full as u64 + 1));
    assert!(state.entries.contains_key(&first_kept.to_string()));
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
