use super::{conversation, prepared};
use crate::lcp::*;

#[test]
fn a_sparse_sweep_visits_only_the_expired_group_and_the_next_deadline() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let ttl = matcher.limits().ttl;
    let later = now + Duration::from_secs(1);
    for id in 0..2048 {
        let at = if id == 1024 { now } else { later };
        matcher.bind("scope", &conversation(id, 1), "a", at).unwrap();
    }

    let store = matcher.store_mut();
    store.operations = 127;
    groups::SWEEP_VISITS.set(0);
    store.tick(now + ttl);
    assert_eq!(groups::SWEEP_VISITS.get(), 2);
    assert_eq!(store.group_count, 2047);
    assert!(store.exact("scope", &conversation(1024, 1).fingerprints).is_none());
    assert!(store.exact("scope", &conversation(1023, 1).fingerprints).is_some());
}

#[test]
fn out_of_order_deadlines_can_be_refreshed_or_removed() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let ttl = matcher.limits().ttl;
    let at = |s| now + Duration::from_secs(s);
    for id in (0..=32).rev() {
        matcher.bind("scope", &conversation(id, 1), "a", at(id.into())).unwrap();
    }
    for id in [13, 1, 16, 4, 0] {
        assert!(matcher.touch("scope", &conversation(id, 1), "a", at(40)));
    }
    for id in [10, 6, 5] {
        assert!(matcher.remove("scope", &conversation(id, 1).fingerprints, "a", 0, at(40)));
    }
    for id in 0..=40 {
        let store = matcher.store_mut();
        store.operations = 127;
        store.tick(at(id.into()) + ttl);
        for key in 0..=32 {
            let live = ![10, 6, 5].contains(&key) && (if [13, 1, 16, 4, 0].contains(&key) { 40 } else { key }) > id;
            assert_eq!(store.exact("scope", &conversation(key, 1).fingerprints).is_some(), live);
        }
    }
}

fn shared_prompt(id: u32) -> Prepared {
    let mut prepared = conversation(id, 600 - id);
    prepared.min_prefix = 1;
    prepared
}

#[test]
fn expiry_of_six_hundred_shared_prompt_conversations_has_bounded_work() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let ttl = matcher.limits().ttl;
    for id in 0..600 {
        matcher.bind("scope", &shared_prompt(id), &id.to_string(), now).unwrap();
    }
    assert_eq!(matcher.store_mut().group_count, 600);
    assert!(matcher.touch("scope", &shared_prompt(599), "599", now + ttl / 2));

    let common = prepared(&[255], 1);
    matcher.store_mut().operations = 127;
    for _ in 0..75 {
        groups::SWEEP_VISITS.set(0);
        ranks::VISITS.set(0);
        let found = matcher.find("scope", &common, now + ttl).unwrap();
        assert_eq!(found.auth, "599");
        assert!(groups::SWEEP_VISITS.get() <= 8);
        assert!(ranks::VISITS.get() <= 800);
    }
    assert_eq!(matcher.store_mut().group_count, 1);
}

#[test]
fn eviction_of_the_shared_prompt_winner_has_bounded_work() {
    let mut matcher = Matcher::new(Limits {
        max_groups: 600,
        ..Default::default()
    });
    let now = Instant::now();
    for id in 0..600 {
        matcher.bind("scope", &shared_prompt(id), &id.to_string(), now).unwrap();
    }
    for id in 1..600 {
        matcher.find("scope", &shared_prompt(id), now).unwrap();
    }
    ranks::VISITS.set(0);
    matcher.bind("scope", &prepared(&[42], 1), "new", now).unwrap();
    let found = matcher.find("scope", &prepared(&[255], 1), now).unwrap();
    assert_eq!(found.auth, "1");
    assert!(ranks::VISITS.get() <= 80);
}

#[test]
fn strict_order_node_pressure_evicts_in_small_batches() {
    const OPEN: u32 = 15_500;
    const TURNS: u32 = 14;
    const REQUESTS: u32 = 230_000;
    let mut matcher = Matcher::default();
    let now = Instant::now();
    for request in 0..REQUESTS {
        let turn = request / OPEN % TURNS;
        let id = request % OPEN + request / (OPEN * TURNS) * OPEN;
        let sequence = conversation(id, 1 + 2 * turn);
        let before = matcher.store_mut().group_count;
        let found = matcher.find("scope", &sequence, now);
        let after_find = matcher.store_mut().group_count;
        assert!(before <= after_find + 16, "find at request {request}");
        if turn > 0 {
            assert_eq!(
                found.as_ref().map(|found| found.auth.as_str()),
                Some("a"),
                "request {request}"
            );
        }
        assert!(matcher.touch("scope", &sequence, "a", now));
        let store = matcher.store_mut();
        let dropped = after_find + 1 - store.group_count;
        assert!(dropped <= 16, "bind at request {request} dropped {dropped} bindings");
        assert!(store.trie.len <= groups::MAX_NODES);
    }
    assert!(matcher.store_mut().group_count < REQUESTS as usize);
}

#[test]
fn compaction_can_find_a_live_tail_while_a_sweep_catches_up() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let ttl = matcher.limits().ttl;
    for first in 0..100 {
        matcher
            .bind("scope", &prepared(&[first, 200, 201], 1), "expired", now)
            .unwrap();
    }
    let live = prepared(&[100, 200, 201], 1);
    matcher.bind("scope", &live, "live", now + ttl / 2).unwrap();
    matcher.store_mut().operations = 127;
    let found = matcher
        .find("scope", &prepared(&[101, 200, 201], 1), now + ttl)
        .unwrap();
    assert!(found.compaction);
    assert_eq!(found.auth, "live");
    assert!(matcher.store_mut().group_count > 1);
}

#[test]
fn compaction_skips_swept_lineage_links_before_they_are_freed() {
    let mut matcher = Matcher::default();
    let now = Instant::now();
    let ttl = matcher.limits().ttl;
    for first in 0..100 {
        matcher
            .bind("scope", &prepared(&[first, 200, 201], 1), "expired", now)
            .unwrap();
    }
    let root = prepared(&[100, 101, 102], 1);
    let middle = prepared(&[103, 101, 102, 104, 105], 1);
    let leaf = prepared(&[106, 104, 105, 101, 102], 1);
    let root_match = matcher.bind("scope", &root, "root", now).unwrap();
    let middle_match = matcher.bind("scope", &middle, "middle", now).unwrap();
    let leaf_match = matcher.bind("scope", &leaf, "leaf", now).unwrap();
    assert_eq!(middle_match.parent, root_match.session);
    assert_eq!(leaf_match.parent, middle_match.session);
    let after = now + ttl / 2;
    assert!(matcher.touch("scope", &root, "root", after));
    assert!(matcher.touch("scope", &leaf, "leaf", after));
    let query = prepared(&[107, 101, 102, 108], 1);
    assert_eq!(matcher.find("scope", &query, after).unwrap().auth, "leaf");
    matcher.store_mut().operations = 127;
    assert!(matcher.find("scope", &query, now + ttl).is_none());
}
