use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Default)]
struct Turn(Arc<AtomicBool>);

impl Retained for Turn {
    fn gone(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

type TestIndex = Index<Turn, ()>;

fn key(target: u8, envelope: u8) -> NativeBindingKey {
    NativeBindingKey {
        target: [target; 32],
        envelope: [envelope; 32],
    }
}

fn record(key: NativeBindingKey, reference: &Arc<str>) -> NativeBinding {
    NativeBinding {
        key,
        reference: reference.clone(),
    }
}

fn publish(index: &TestIndex, owner: &HistoryScope, binding: Option<NativeBinding>) -> (ResponseId, Turn) {
    let id = ResponseId::random();
    let turn = Turn::default();
    assert!(index.reserve(8, id, false));
    index.fill(id, owner.clone(), turn.clone(), false, None, binding);
    (id, turn)
}

fn bind(index: &TestIndex, owner: &HistoryScope, id: ResponseId, binding: NativeBinding) -> bool {
    index
        .slots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .bind_native(owner, id, binding)
}

fn contains_entry(index: &TestIndex, id: ResponseId) -> bool {
    index.slots.lock().unwrap().as_ref().unwrap().entries.contains_key(&id)
}

#[test]
fn two_compatible_targets_on_one_revision_select_only_the_requested_binding() {
    let scope = HistoryScope::Open;
    let index = TestIndex::default();
    let x: Arc<str> = "synthetic-ref-x".into();
    let y: Arc<str> = "synthetic-ref-y".into();
    let x_key = key(1, 1);
    let y_key = key(2, 1);
    for [(first_key, first), (second_key, second)] in [[(x_key, &x), (y_key, &y)], [(y_key, &y), (x_key, &x)]] {
        let (id, _) = publish(&index, &scope, None);
        assert!(bind(&index, &scope, id, record(first_key, first)));
        assert!(
            bind(&index, &scope, id, record(second_key, second)),
            "the second target must fit on the same revision"
        );
        for (wanted, reference) in [(x_key, &x), (y_key, &y)] {
            let selected = index.native_binding(&scope, id, wanted).expect("target binding");
            assert!(Arc::ptr_eq(&selected.reference, reference));
        }
        assert!(
            index.native_binding(&scope, id, key(2, 3)).is_none(),
            "a changed envelope cannot match"
        );
        assert!(
            index.native_binding(&scope, id, key(3, 1)).is_none(),
            "a third target cannot match"
        );
    }
}

#[test]
fn rejection_removes_only_the_exact_observation_of_the_requested_revision() {
    let scope = HistoryScope::Control("owner".into());
    let index = TestIndex::default();
    let text: Arc<str> = "same-synthetic-reference".into();
    let [x, y, new_y] = [key(1, 1), key(2, 1), key(2, 2)];
    let (id, _) = publish(&index, &scope, Some(record(x, &text)));
    let (sibling, _) = publish(&index, &scope, Some(record(y, &text)));
    assert!(bind(&index, &scope, id, record(y, &text)));
    let old_y = index.native_binding(&scope, id, y).unwrap();
    std::thread::scope(|threads| {
        let (replaced, reject) = std::sync::mpsc::channel();
        let (index, scope, old_y) = (&index, &scope, &old_y);
        threads.spawn(move || {
            reject.recv().unwrap();
            index.invalidate_native(scope, id, old_y);
        });
        assert!(bind(index, scope, id, record(y, &text)));
        replaced.send(()).unwrap();
    });
    let current_y = index
        .native_binding(&scope, id, y)
        .expect("late rejection must not remove an identical replacement");
    assert!(!Arc::ptr_eq(&old_y, &current_y));
    index.invalidate_native(&scope, sibling, &current_y);
    assert!(index.native_binding(&scope, sibling, y).is_some());
    assert!(Arc::ptr_eq(&current_y, &index.native_binding(&scope, id, y).unwrap()));
    assert!(bind(&index, &scope, id, record(new_y, &text)));
    assert!(
        index.native_binding(&scope, id, y).is_none(),
        "the latest envelope replaces its target's old envelope"
    );
    let current_y = index.native_binding(&scope, id, new_y).unwrap();
    index.invalidate_native(&scope, id, &current_y);
    assert!(index.native_binding(&scope, id, new_y).is_none());
    assert!(index.native_binding(&scope, id, x).is_some());
    assert!(index.native_binding(&scope, sibling, y).is_some());
}

#[test]
fn bindings_are_bounded_and_replacement_at_capacity_does_not_evict_a_sibling() {
    let scope = HistoryScope::Open;
    let index = TestIndex::default();
    let text: Arc<str> = "bounded-fixture".into();
    let (id, _) = publish(&index, &scope, None);
    for target in 0..8 {
        assert!(bind(&index, &scope, id, record(key(target, 1), &text)));
    }
    assert!(!bind(&index, &scope, id, record(key(8, 1), &text)));
    assert!(bind(&index, &scope, id, record(key(0, 2), &text)));
    assert!(index.native_binding(&scope, id, key(0, 1)).is_none());
    assert!(index.native_binding(&scope, id, key(0, 2)).is_some());
    for target in 1..8 {
        assert!(index.native_binding(&scope, id, key(target, 1)).is_some());
    }
    assert!(index.native_binding(&scope, id, key(8, 1)).is_none());
    assert!(index.lookup(&scope, id, None).is_some());
}

#[test]
fn native_binding_access_checks_scope_before_expiry_and_never_resurrects_a_revision() {
    let scope = HistoryScope::Legacy {
        key: [1; 32],
        source: "source",
    };
    let foreign = HistoryScope::Legacy {
        key: [1; 32],
        source: "other",
    };
    let index = TestIndex::default();
    let text: Arc<str> = "synthetic-retained-reference".into();
    let [x, y] = [key(1, 1), key(2, 1)];
    for expired in [true, false] {
        let (id, turn) = publish(&index, &scope, Some(record(x, &text)));
        let observed = index.native_binding(&scope, id, x).unwrap();
        assert!(bind(&index, &scope, id, record(y, &text)));
        turn.0.store(expired, Ordering::Relaxed);
        assert!(index.native_binding(&foreign, id, x).is_none());
        assert!(!bind(&index, &foreign, id, record(x, &text)));
        index.invalidate_native(&foreign, id, &observed);
        assert!(index.resource(&foreign, id, Action::Delete).is_none());
        assert!(index.lookup(&foreign, id, None).is_none());
        assert!(
            contains_entry(&index, id),
            "foreign access must not reap even a gone entry"
        );
        if expired {
            assert!(index.native_binding(&scope, id, x).is_none());
        } else {
            assert!(Arc::ptr_eq(&observed, &index.native_binding(&scope, id, x).unwrap()));
            assert!(matches!(
                index.resource(&scope, id, Action::Delete),
                Some(Resource::Deleted(None))
            ));
        }
        assert!(!contains_entry(&index, id));
        assert!(index.native_binding(&scope, id, y).is_none());
        assert!(!bind(&index, &scope, id, record(x, &text)));
        assert!(!contains_entry(&index, id));
    }
}

#[test]
fn guarded_native_bindings_reject_invalid_references_unpublished_and_socket_only_turns() {
    let scope = HistoryScope::Control("owner".into());
    let foreign = HistoryScope::Control("foreign".into());
    let index = TestIndex::default();
    let text: Arc<str> = "fixture".into();
    let x = key(1, 1);
    let pending = ResponseId::random();
    assert!(index.reserve(8, pending, false));
    assert!(!bind(&index, &scope, pending, record(x, &text)));
    let pin = SocketKey::default();
    let turn = Turn::default();
    index.fill(
        pending,
        scope.clone(),
        turn.clone(),
        false,
        Some(&pin),
        Some(record(x, &text)),
    );
    assert!(index.native_binding(&scope, pending, x).is_none());
    assert!(!bind(&index, &scope, pending, record(x, &text)));
    turn.0.store(true, Ordering::Relaxed);
    assert!(index.lookup(&foreign, pending, Some(&pin)).is_none());
    assert!(contains_entry(&index, pending));
    assert!(index.lookup(&scope, pending, Some(&pin)).is_none());
    assert!(!contains_entry(&index, pending));

    for invalid in [" \t".into(), "α".repeat(513).into()] {
        let (id, _) = publish(&index, &scope, Some(record(x, &invalid)));
        assert!(index.native_binding(&scope, id, x).is_none());
        assert!(!bind(&index, &scope, id, record(x, &invalid)));
        assert!(index.lookup(&scope, id, None).is_some());
    }
    let id = ResponseId::random();
    assert!(index.start(
        8,
        id,
        scope.clone(),
        Pending {
            model: "fixture".into(),
            created_at: 0,
            state: Phase::Running
        },
        ()
    ));
    assert!(index.reserve(8, id, true));
    assert!(!bind(&index, &scope, id, record(x, &text)));
    index.fill(id, foreign.clone(), Turn::default(), true, None, Some(record(x, &text)));
    assert!(index.native_binding(&foreign, id, x).is_none());
    index.fill(id, scope.clone(), Turn::default(), true, None, Some(record(x, &text)));
    assert!(index.native_binding(&scope, id, x).is_some());
}
