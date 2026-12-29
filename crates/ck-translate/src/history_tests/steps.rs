use super::fixture::{CODEX_A, CODEX_B, Rig, Source, To, attempt};
use ck_provider::codec::{
    document::{CHILD_STEPS, Value as Field},
    provenance::drop_foreign,
};
use serde_json::json;

#[test]
fn continuation_steps_grow_with_bound_items() {
    let steps = |count: usize| {
        let rig = Rig::sized(64 << 20);
        let input: Vec<_> = (0..count)
            .map(|i| json!({"type":"reasoning","id":format!("rs_{i}"),"summary":[],"encrypted_content":"data"}))
            .collect();
        let first = rig.request(json!({"model":"m","input":input}));
        let answer = rig.stored(Source::Chat, 4096);
        CHILD_STEPS.set(0);
        let (mut owner, mut doc, media) = rig.expand(json!({"model":"m","input":"again"}), &first, &answer, CODEX_A);
        let expansion = CHILD_STEPS.replace(0);
        attempt(&mut owner, &mut doc, &media, CODEX_A, To::Chat).unwrap();
        let chat = CHILD_STEPS.replace(0);
        // Interleave producers so removing a foreign item has to skip the survivors.
        let x = doc.required(doc.root(), "x_ck").unwrap();
        let replay = doc.required(x, "replay").unwrap();
        let entries: Vec<_> = doc.children(replay).unwrap().collect();
        assert_eq!(entries.len(), count);
        for &entry in entries.iter().step_by(2) {
            let tag = doc.set(entry, "producer", Field::Object).unwrap();
            doc.set(tag, "provider", Field::Text(CODEX_A.provider)).unwrap();
            doc.set(tag, "credential", Field::Text(CODEX_A.credential)).unwrap();
        }
        CHILD_STEPS.set(0);
        drop_foreign(&mut owner, &mut doc, CODEX_B).unwrap();
        let foreign = CHILD_STEPS.get();
        assert!(doc.children(replay).unwrap().eq(entries.into_iter().skip(1).step_by(2)));
        [expansion, chat, foreign]
    };
    let (n, twice) = (steps(240), steps(480));
    for i in 0..n.len() {
        assert!(twice[i] * 10 < n[i] * 24, "{n:?} -> {twice:?}");
    }
}
